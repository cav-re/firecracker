// Copyright 2026 Pixec. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Reads a snapshot of format version 12, which `v1.16.2-cav.7` writes (Cav snapshot format 1),
//! for one Cav release, so that an upgraded host restores the microVMs it suspended. Removed with
//! the next snapshot format.
//!
//! Version 13 adds the shadow stack pointer to an x86_64 vCPU's state. A version 12 vCPU state
//! has none, which restores the vCPU as the build that wrote it did.

use serde::Deserialize;

use super::{DisplayedMicrovmState, MicrovmState, VmInfo};
use crate::device_manager::DevicesState;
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
struct MicrovmStateV12 {
    vm_info: VmInfo,
    kvm_state: KvmState,
    vm_state: VmState,
    vcpu_states: Vec<VcpuStateV12>,
    device_states: DevicesState,
}

impl From<MicrovmStateV12> for MicrovmState {
    fn from(state: MicrovmStateV12) -> Self {
        MicrovmState {
            vm_info: state.vm_info,
            kvm_state: state.kvm_state,
            vm_state: state.vm_state,
            vcpu_states: state.vcpu_states.into_iter().map(VcpuState::from).collect(),
            device_states: state.device_states,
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
