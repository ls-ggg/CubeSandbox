// Copyright © 2026 Tencent Inc.
//
// SPDX-License-Identifier: Apache-2.0

//! 教学用 virtio 后端，没有产品功能。
//!
//! virtio 分成两截：
//!
//! * 传输层（本 VMM 里是 virtio-pci）负责 PCI 配置空间、特性协商、队列寄存器。
//!   客户机 `lspci` 能看见设备，是因为传输层在建虚拟机时就把 PCI 设备挂上了，
//!   此时后端线程还没启动。
//! * 后端（本文件）在驱动把状态写成 `DRIVER_OK` 之后才被 `activate`。
//!   传输层交给后端三样东西：客户机内存、一条 virtqueue 及其 kick eventfd、
//!   用来通知 used ring 的中断回调。
//!
//! 一条请求约定成两个描述符，按顺序：
//!
//! 1. 设备可读，至少 4 字节：驱动写入的小端 token
//! 2. 设备可写，至少 4 字节：后端把同一个 token 抄回去
//!
//! 默认不创建。shim 进程环境变量 `CUBE_VIRTIO_DEMO=1` 才挂上。
//! virtio 设备号 `0x7f`（规范里未分配），现代 PCI 设备号是 `0x1040 + 0x7f = 0x10bf`，
//! 厂商号仍是 virtio 的 `0x1af4`。客户机没有对应驱动，所以不会绑定，队列路径不会跑。

use super::Error as DeviceError;
use super::{
    ActivateResult, EpollHelper, EpollHelperError, EpollHelperHandler, VirtioCommon, VirtioDevice,
    VirtioDeviceType, EPOLL_HELPER_EVENT_LAST, VIRTIO_F_IOMMU_PLATFORM, VIRTIO_F_VERSION_1,
};
use crate::seccomp_filters::Thread;
use crate::thread_helper::spawn_virtio_thread;
use crate::GuestMemoryMmap;
use crate::{VirtioInterrupt, VirtioInterruptType};
use anyhow::anyhow;
use seccompiler::SeccompAction;
use serde::{Deserialize, Serialize};
use std::os::unix::io::AsRawFd;
use std::result;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Barrier};
use thiserror::Error;
use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, GuestAddressSpace, GuestMemoryAtomic};
use vm_migration::{Migratable, MigratableError, Pausable, Snapshot, Snapshottable, Transportable};
use vm_virtio::{AccessPlatform, Translatable};
use vmm_sys_util::eventfd::EventFd;

const QUEUE_SIZE: u16 = 64;
const QUEUE_SIZES: &[u16] = &[QUEUE_SIZE];
const TOKEN_LEN: usize = 4;

/// 规范未分配的设备号。必须小到 `0x1040 + id` 仍能放进 16 位 PCI 设备号。
pub const DEVICE_ID: u32 = 0x7f;
/// 配置空间里的 4 字节魔数，ASCII `VDEM`。驱动可读，本后端不解释它。
pub const CONFIG_MAGIC: u32 = 0x5644_454d;

// epoll 事件号。前几个留给 kill / pause，队列 kick 从下一位开始。
const QUEUE_AVAIL_EVENT: u16 = EPOLL_HELPER_EVENT_LAST + 1;

#[derive(Error, Debug)]
enum Error {
    #[error("Descriptor chain too short")]
    DescriptorChainTooShort,
    #[error("Invalid descriptor")]
    InvalidDescriptor,
    #[error("Failed to access guest memory: {0}")]
    GuestMemory(vm_memory::guest_memory::Error),
    #[error("Failed adding used index: {0}")]
    QueueAddUsed(virtio_queue::Error),
}

/// 队列线程的上下文。kick 到来时由 `handle_event` 调用 `process_queue`。
struct DemoEpollHandler {
    mem: GuestMemoryAtomic<GuestMemoryMmap>,
    queue: Queue,
    interrupt_cb: Arc<dyn VirtioInterrupt>,
    queue_evt: EventFd,
    kill_evt: EventFd,
    pause_evt: EventFd,
    access_platform: Option<Arc<dyn AccessPlatform>>,
}

impl DemoEpollHandler {
    /// 把 avail ring 上所有链处理完。
    ///
    /// 驱动先把描述符链挂到 avail ring，再写 kick eventfd。
    /// 这里弹出链、读 token、写回、`add_used`。返回值表示要不要发中断。
    fn process_queue(&mut self) -> result::Result<bool, Error> {
        let mut used_descs = false;
        while let Some(mut desc_chain) = self.queue.pop_descriptor_chain(self.mem.memory()) {
            let readable = desc_chain.next().ok_or(Error::DescriptorChainTooShort)?;
            if readable.is_write_only() || readable.len() < TOKEN_LEN as u32 {
                return Err(Error::InvalidDescriptor);
            }
            let mut token = [0u8; TOKEN_LEN];
            desc_chain
                .memory()
                .read_slice(
                    &mut token,
                    readable
                        .addr()
                        .translate_gva(self.access_platform.as_ref(), TOKEN_LEN),
                )
                .map_err(Error::GuestMemory)?;

            let writable = desc_chain.next().ok_or(Error::DescriptorChainTooShort)?;
            if !writable.is_write_only() || writable.len() < TOKEN_LEN as u32 {
                return Err(Error::InvalidDescriptor);
            }
            desc_chain
                .memory()
                .write_slice(
                    &token,
                    writable
                        .addr()
                        .translate_gva(self.access_platform.as_ref(), TOKEN_LEN),
                )
                .map_err(Error::GuestMemory)?;

            // head_index 是这条链的第一个描述符。长度是设备写入可写描述符的字节数。
            self.queue
                .add_used(
                    desc_chain.memory(),
                    desc_chain.head_index(),
                    TOKEN_LEN as u32,
                )
                .map_err(Error::QueueAddUsed)?;
            used_descs = true;
        }
        Ok(used_descs)
    }

    fn signal_used_queue(&self) -> result::Result<(), DeviceError> {
        self.interrupt_cb
            .trigger(VirtioInterruptType::Queue(0))
            .map_err(|e| {
                error!("Failed to signal used queue: {:?}", e);
                DeviceError::FailedSignalingUsedQueue(e)
            })
    }

    fn run(
        &mut self,
        paused: Arc<AtomicBool>,
        paused_sync: Arc<Barrier>,
    ) -> result::Result<(), EpollHelperError> {
        let mut helper = EpollHelper::new(&self.kill_evt, &self.pause_evt)?;
        helper.add_event(self.queue_evt.as_raw_fd(), QUEUE_AVAIL_EVENT)?;
        helper.run(paused, paused_sync, self)?;
        Ok(())
    }
}

impl EpollHelperHandler for DemoEpollHandler {
    fn handle_event(
        &mut self,
        _helper: &mut EpollHelper,
        event: &epoll::Event,
    ) -> result::Result<(), EpollHelperError> {
        let ev_type = event.data as u16;
        match ev_type {
            QUEUE_AVAIL_EVENT => {
                // 驱动踢了队列。读掉 eventfd，否则它一直可读，epoll 会空转。
                self.queue_evt.read().map_err(|e| {
                    EpollHelperError::HandleEvent(anyhow!("Failed to get queue event: {:?}", e))
                })?;
                let needs_notification = self.process_queue().map_err(|e| {
                    EpollHelperError::HandleEvent(anyhow!("Failed to process queue: {:?}", e))
                })?;
                if needs_notification {
                    self.signal_used_queue().map_err(|e| {
                        EpollHelperError::HandleEvent(anyhow!(
                            "Failed to signal used queue: {:?}",
                            e
                        ))
                    })?;
                }
            }
            _ => {
                return Err(EpollHelperError::HandleEvent(anyhow!(
                    "Unexpected event: {}",
                    ev_type
                )));
            }
        }
        Ok(())
    }
}

/// 把驱动发来的 4 字节 token 原样抄回驱动的 virtio 设备。
pub struct Demo {
    common: VirtioCommon,
    id: String,
    seccomp_action: SeccompAction,
    exit_evt: EventFd,
}

#[derive(Serialize, Deserialize)]
pub struct DemoState {
    pub avail_features: u64,
    pub acked_features: u64,
}

impl Demo {
    pub fn new(
        id: String,
        iommu: bool,
        seccomp_action: SeccompAction,
        exit_evt: EventFd,
        state: Option<DemoState>,
    ) -> Demo {
        let (avail_features, acked_features) = if let Some(state) = state {
            info!("Restoring virtio-demo {}", id);
            (state.avail_features, state.acked_features)
        } else {
            let mut avail_features = 1u64 << VIRTIO_F_VERSION_1;
            if iommu {
                avail_features |= 1u64 << VIRTIO_F_IOMMU_PLATFORM;
            }
            (avail_features, 0)
        };

        Demo {
            common: VirtioCommon {
                device_type: DEVICE_ID,
                queue_sizes: QUEUE_SIZES.to_vec(),
                paused_sync: Some(Arc::new(Barrier::new(2))),
                avail_features,
                acked_features,
                min_queues: 1,
                ..Default::default()
            },
            id,
            seccomp_action,
            exit_evt,
        }
    }

    fn state(&self) -> DemoState {
        DemoState {
            avail_features: self.common.avail_features,
            acked_features: self.common.acked_features,
        }
    }

    fn config_bytes(&self) -> [u8; TOKEN_LEN] {
        CONFIG_MAGIC.to_le_bytes()
    }
}

impl Drop for Demo {
    fn drop(&mut self) {
        if let Some(kill_evt) = self.common.kill_evt.take() {
            let _ = kill_evt.write(1);
        }
    }
}

impl VirtioDevice for Demo {
    fn device_type(&self) -> u32 {
        self.common.device_type
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.common.queue_sizes
    }

    fn features(&self) -> u64 {
        self.common.avail_features
    }

    fn ack_features(&mut self, value: u64) {
        self.common.ack_features(value)
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        self.read_config_from_slice(&self.config_bytes(), offset, data);
    }

    fn activate(
        &mut self,
        mem: GuestMemoryAtomic<GuestMemoryMmap>,
        interrupt_cb: Arc<dyn VirtioInterrupt>,
        mut queues: Vec<(usize, Queue, EventFd)>,
    ) -> ActivateResult {
        // 检查队列条数，并留下 kick / 中断 fd 的副本，reset 和 pause 还要能找到这条线程。
        self.common.activate(&queues, &interrupt_cb)?;
        let (kill_evt, pause_evt) = self.common.dup_eventfds();
        let (_, queue, queue_evt) = queues.remove(0);

        let mut handler = DemoEpollHandler {
            mem,
            queue,
            interrupt_cb,
            queue_evt,
            kill_evt,
            pause_evt,
            access_platform: self.common.access_platform.clone(),
        };

        let paused = self.common.paused.clone();
        let paused_sync = self.common.paused_sync.clone();
        let mut epoll_threads = Vec::new();
        spawn_virtio_thread(
            &self.id,
            &self.seccomp_action,
            Thread::VirtioDemo,
            &mut epoll_threads,
            &self.exit_evt,
            move || handler.run(paused, paused_sync.unwrap()),
        )?;
        self.common.epoll_threads = Some(epoll_threads);

        event!("virtio-device", "activated", "id", &self.id);
        Ok(())
    }

    fn reset(&mut self) -> Option<Arc<dyn VirtioInterrupt>> {
        let result = self.common.reset();
        event!("virtio-device", "reset", "id", &self.id);
        result
    }

    fn set_access_platform(&mut self, access_platform: Arc<dyn AccessPlatform>) {
        self.common.set_access_platform(access_platform)
    }
}

impl Pausable for Demo {
    fn pause(&mut self) -> result::Result<(), MigratableError> {
        self.common.pause()
    }

    fn resume(&mut self) -> result::Result<(), MigratableError> {
        self.common.resume()
    }
}

impl Snapshottable for Demo {
    fn id(&self) -> String {
        self.id.clone()
    }

    fn snapshot(&mut self) -> std::result::Result<Snapshot, MigratableError> {
        Snapshot::new_from_state(&self.id, &self.state())
    }
}

impl Transportable for Demo {}
impl Migratable for Demo {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VirtioDevice;

    #[test]
    fn config_exposes_magic_and_one_queue() {
        let demo = Demo::new(
            "demo".into(),
            false,
            SeccompAction::Allow,
            EventFd::new(0).unwrap(),
            None,
        );
        assert_eq!(DEVICE_ID, VirtioDeviceType::Demo as u32);
        assert_eq!(demo.device_type(), DEVICE_ID);
        assert_eq!(demo.queue_max_sizes(), &[QUEUE_SIZE]);
        assert_ne!(demo.features() & (1u64 << VIRTIO_F_VERSION_1), 0);
        assert_eq!(demo.features() & (1u64 << VIRTIO_F_IOMMU_PLATFORM), 0);

        let mut buf = [0u8; TOKEN_LEN];
        demo.read_config(0, &mut buf);
        assert_eq!(u32::from_le_bytes(buf), CONFIG_MAGIC);
    }

    #[test]
    fn iommu_feature_is_offered_only_when_requested() {
        let demo = Demo::new(
            "demo".into(),
            true,
            SeccompAction::Allow,
            EventFd::new(0).unwrap(),
            None,
        );
        assert_ne!(demo.features() & (1u64 << VIRTIO_F_IOMMU_PLATFORM), 0);
    }
}
