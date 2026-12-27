// Copyright 2026 Pixec. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Reads a snapshot of format version 12, which Cav Silo 0.4.0's Firecracker
//! (`v1.16.2-burrow.2+d01c41fd`) writes (Cav snapshot format 1), for one Cav release, so that an
//! upgraded host restores the microVMs it suspended. Removed with the next snapshot format.
//!
//! Version 13 adds the shadow stack pointer to an x86_64 vCPU's state, and a block device's poll
//! time. A version 12 vCPU state has no shadow stack pointer, and a version 12 block device has one
//! queue offering 256 elements and does not poll, which restores both as the build that wrote them
//! did.

use serde::Deserialize;

use super::{DisplayedMicrovmState, MicrovmState, VmInfo};
use crate::device_manager::DevicesState;
use crate::device_manager::pci_mngr::{self, PciDevicesState};
use crate::device_manager::persist::{
    ACPIDeviceManagerState, DeviceStates, MmdsState, SerialState, VirtioDeviceState,
};
use crate::devices::virtio::balloon::persist::BalloonState;
use crate::devices::virtio::block::persist::BlockState;
use crate::devices::virtio::block::vhost_user::persist::VhostUserBlockState;
use crate::devices::virtio::block::virtio::persist::VirtioBlockStateV12;
use crate::devices::virtio::mem::persist::VirtioMemState;
use crate::devices::virtio::net::persist::NetState;
use crate::devices::virtio::pmem::persist::PmemState;
use crate::devices::virtio::rng::persist::EntropyState;
use crate::devices::virtio::vsock::persist::VsockState;
use crate::snapshot::Snapshot;
use crate::vstate::kvm::KvmState;
use crate::vstate::vcpu::VcpuState;
use crate::vstate::vm::VmState;

const MAJOR: u64 = 12;

#[cfg(target_arch = "x86_64")]
#[derive(Deserialize)]
struct VcpuStateV12 {
    cpuid: kvm_bindings::CpuId,
    saved_msrs: Vec<kvm_bindings::Msrs>,
    debug_regs: kvm_bindings::kvm_debugregs,
    lapic: kvm_bindings::kvm_lapic_state,
    mp_state: kvm_bindings::kvm_mp_state,
    regs: kvm_bindings::kvm_regs,
    sregs: kvm_bindings::kvm_sregs,
    vcpu_events: kvm_bindings::kvm_vcpu_events,
    xcrs: kvm_bindings::kvm_xcrs,
    xsave: kvm_bindings::Xsave,
    tsc_khz: Option<u32>,
    nested_state: Option<kvm_ioctls::KvmNestedStateBuffer>,
}

#[cfg(target_arch = "x86_64")]
impl From<VcpuStateV12> for VcpuState {
    fn from(state: VcpuStateV12) -> Self {
        VcpuState {
            cpuid: state.cpuid,
            saved_msrs: state.saved_msrs,
            debug_regs: state.debug_regs,
            lapic: state.lapic,
            mp_state: state.mp_state,
            regs: state.regs,
            sregs: state.sregs,
            vcpu_events: state.vcpu_events,
            xcrs: state.xcrs,
            xsave: state.xsave,
            tsc_khz: state.tsc_khz,
            nested_state: state.nested_state,
            guest_ssp: None,
        }
    }
}

// An aarch64 vCPU's state is the same in both versions.
#[cfg(target_arch = "aarch64")]
type VcpuStateV12 = VcpuState;

#[derive(Deserialize)]
enum BlockStateV12 {
    Virtio(VirtioBlockStateV12),
    VhostUser(VhostUserBlockState),
}

impl From<BlockStateV12> for BlockState {
    fn from(state: BlockStateV12) -> Self {
        match state {
            BlockStateV12::Virtio(state) => BlockState::Virtio(state.into()),
            BlockStateV12::VhostUser(state) => BlockState::VhostUser(state),
        }
    }
}

fn mmio_blocks(
    blocks: Vec<VirtioDeviceState<BlockStateV12>>,
) -> Vec<VirtioDeviceState<BlockState>> {
    blocks
        .into_iter()
        .map(|block| VirtioDeviceState {
            device_id: block.device_id,
            device_state: block.device_state.into(),
            transport_state: block.transport_state,
            device_info: block.device_info,
        })
        .collect()
}

fn pci_blocks(
    blocks: Vec<pci_mngr::VirtioDeviceState<BlockStateV12>>,
) -> Vec<pci_mngr::VirtioDeviceState<BlockState>> {
    blocks
        .into_iter()
        .map(|block| pci_mngr::VirtioDeviceState {
            device_id: block.device_id,
            sbdf: block.sbdf,
            device_state: block.device_state.into(),
            transport_state: block.transport_state,
        })
        .collect()
}

#[derive(Deserialize)]
struct DeviceStatesV12 {
    #[cfg(target_arch = "aarch64")]
    legacy_devices: Vec<crate::device_manager::persist::ConnectedLegacyState>,
    block_devices: Vec<VirtioDeviceState<BlockStateV12>>,
    net_devices: Vec<VirtioDeviceState<NetState>>,
    vsock_device: Option<VirtioDeviceState<VsockState>>,
    balloon_device: Option<VirtioDeviceState<BalloonState>>,
    mmds: Option<MmdsState>,
    entropy_device: Option<VirtioDeviceState<EntropyState>>,
    pmem_devices: Vec<VirtioDeviceState<PmemState>>,
    memory_device: Option<VirtioDeviceState<VirtioMemState>>,
}

#[derive(Deserialize)]
struct PciDevicesStateV12 {
    pci_enabled: bool,
    block_devices: Vec<pci_mngr::VirtioDeviceState<BlockStateV12>>,
    net_devices: Vec<pci_mngr::VirtioDeviceState<NetState>>,
    vsock_device: Option<pci_mngr::VirtioDeviceState<VsockState>>,
    balloon_device: Option<pci_mngr::VirtioDeviceState<BalloonState>>,
    mmds: Option<MmdsState>,
    entropy_device: Option<pci_mngr::VirtioDeviceState<EntropyState>>,
    pmem_devices: Vec<pci_mngr::VirtioDeviceState<PmemState>>,
    memory_device: Option<pci_mngr::VirtioDeviceState<VirtioMemState>>,
}

#[derive(Deserialize)]
struct DevicesStateV12 {
    mmio_state: DeviceStatesV12,
    acpi_state: ACPIDeviceManagerState,
    pci_state: PciDevicesStateV12,
    serial_state: Option<SerialState>,
}

impl From<DevicesStateV12> for DevicesState {
    fn from(state: DevicesStateV12) -> Self {
        let mmio = state.mmio_state;
        let pci = state.pci_state;
        DevicesState {
            mmio_state: DeviceStates {
                #[cfg(target_arch = "aarch64")]
                legacy_devices: mmio.legacy_devices,
                block_devices: mmio_blocks(mmio.block_devices),
                net_devices: mmio.net_devices,
                vsock_device: mmio.vsock_device,
                balloon_device: mmio.balloon_device,
                mmds: mmio.mmds,
                entropy_device: mmio.entropy_device,
                pmem_devices: mmio.pmem_devices,
                memory_device: mmio.memory_device,
                display_devices: Vec::new(),
            },
            acpi_state: state.acpi_state,
            pci_state: PciDevicesState {
                pci_enabled: pci.pci_enabled,
                block_devices: pci_blocks(pci.block_devices),
                net_devices: pci.net_devices,
                vsock_device: pci.vsock_device,
                balloon_device: pci.balloon_device,
                mmds: pci.mmds,
                entropy_device: pci.entropy_device,
                pmem_devices: pci.pmem_devices,
                memory_device: pci.memory_device,
                display_devices: Vec::new(),
            },
            serial_state: state.serial_state,
        }
    }
}

#[derive(Deserialize)]
struct MicrovmStateV12 {
    vm_info: VmInfo,
    kvm_state: KvmState,
    vm_state: VmState,
    vcpu_states: Vec<VcpuStateV12>,
    device_states: DevicesStateV12,
}

impl From<MicrovmStateV12> for MicrovmState {
    fn from(state: MicrovmStateV12) -> Self {
        MicrovmState {
            vm_info: state.vm_info,
            kvm_state: state.kvm_state,
            vm_state: state.vm_state,
            vcpu_states: state.vcpu_states.into_iter().map(VcpuState::from).collect(),
            device_states: state.device_states.into(),
        }
    }
}

/// The microVM state a version 12 snapshot in `buf` holds, or `None` if it is not one.
pub(super) fn load(buf: &[u8]) -> Option<MicrovmState> {
    if let Ok(snapshot) = Snapshot::<MicrovmStateV12>::load_major(&mut &buf[..], MAJOR) {
        return Some(snapshot.data.into());
    }
    let snapshot =
        Snapshot::<DisplayedMicrovmState<MicrovmStateV12>>::load_major(&mut &buf[..], MAJOR)
            .ok()?;
    let DisplayedMicrovmState { state, display } = snapshot.data;
    let mut state = MicrovmState::from(state);
    state.device_states.mmio_state.display_devices = display.mmio;
    state.device_states.pci_state.display_devices = display.pci;
    Some(state)
}
