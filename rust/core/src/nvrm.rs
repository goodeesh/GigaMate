//! NVIDIA RM Aux Power State setter (port of `usbc_power.set_nvidia_aux_power_state`).
//!
//! Uses the same non-privileged `/dev/nvidiactl` ioctls as the Python daemon to
//! lift the driver's "Undersized Power Source" AUX P1 cap (0 = P0/unlocked).
//! Strictly sleep-safe: refuses to open the device nodes unless the dGPU is
//! present, NVIDIA, awake and not gated off.

#![allow(dead_code)]

use std::os::unix::io::AsRawFd;
use std::path::Path;

const NV_IOCTL_MAGIC: u64 = b'F' as u64;
const NV_IOCTL_BASE: u64 = 200;
const ESC_CARD_INFO: u64 = NV_IOCTL_BASE;
const ESC_ATTACH_GPUS_TO_FD: u64 = NV_IOCTL_BASE + 12;
const ESC_RM_FREE: u64 = 0x29;
const ESC_RM_CONTROL: u64 = 0x2A;
const ESC_RM_ALLOC: u64 = 0x2B;

const NV01_ROOT_CLIENT: u32 = 0x0000_0041;
const NV01_DEVICE_0: u32 = 0x0000_0080;
const NV20_SUBDEVICE_0: u32 = 0x0000_2080;
const H_DEVICE: u32 = 0xBEEF_0080;
const H_SUBDEVICE: u32 = 0xBEEF_2080;
const CMD_SET_AUX_POWER_STATE: u32 = 0x2080_2092;

extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

fn iowr(nr: u64, size: usize) -> u64 {
    (3u64 << 30) | ((size as u64) << 16) | (NV_IOCTL_MAGIC << 8) | nr
}

fn put_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(buf: &mut [u8], off: usize, value: u64) {
    buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap_or([0; 4]))
}

/// `_nvrm_alloc`: returns (status, handle).
fn alloc(
    fd: i32,
    h_root: u32,
    h_parent: u32,
    h_new: u32,
    class: u32,
    param: Option<&mut [u8]>,
) -> (u32, u32) {
    let mut buf = [0u8; 32];
    put_u32(&mut buf, 0, h_root);
    put_u32(&mut buf, 4, h_parent);
    put_u32(&mut buf, 8, h_new);
    put_u32(&mut buf, 12, class);
    let (ptr, size) = match param {
        Some(param) => (param.as_mut_ptr() as u64, param.len() as u32),
        None => (0, 0),
    };
    put_u64(&mut buf, 16, ptr);
    put_u32(&mut buf, 24, size);
    unsafe {
        ioctl(fd, iowr(ESC_RM_ALLOC, buf.len()), buf.as_mut_ptr());
    }
    let status = get_u32(&buf, 28);
    let new_out = get_u32(&buf, 8);
    let handle = if new_out != 0 { new_out } else { get_u32(&buf, 0) };
    (status, handle)
}

fn free(fd: i32, h_root: u32, h_parent: u32, h_obj: u32) {
    let mut buf = [0u8; 16];
    put_u32(&mut buf, 0, h_root);
    put_u32(&mut buf, 4, h_parent);
    put_u32(&mut buf, 8, h_obj);
    unsafe {
        ioctl(fd, iowr(ESC_RM_FREE, buf.len()), buf.as_mut_ptr());
    }
}

/// `_nvrm_attach_gpu_to_ctl`: bind the first GPU to this control fd.
fn attach_gpu(fd: i32) {
    const CARD_SZ: usize = 72;
    let mut buf = [0u8; CARD_SZ * 4];
    unsafe {
        ioctl(fd, iowr(ESC_CARD_INFO, buf.len()), buf.as_mut_ptr());
    }
    for idx in 0..4 {
        let base = idx * CARD_SZ;
        if buf[base] == 0 {
            continue;
        }
        let gpu_id = get_u32(&buf, base + 16);
        let mut arr = gpu_id.to_le_bytes();
        unsafe {
            ioctl(fd, iowr(ESC_ATTACH_GPUS_TO_FD, arr.len()), arr.as_mut_ptr());
        }
        return;
    }
}

/// Set the NVIDIA Aux Power State (`0` = P0/unlocked .. `4` = P4).
pub fn set_aux_power_state(state: i64) -> Result<(), String> {
    if !(0..=4).contains(&state) {
        return Err(format!("invalid_state:{state}"));
    }
    let gpu = crate::world::gpu_info();
    if !gpu.present || gpu.vendor != "nvidia" || gpu.gated_off() || gpu.status != "active" {
        return Err("gpu_not_active".to_string());
    }
    let ctl = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(Path::new("/dev/nvidiactl"))
        .map_err(|err| format!("open_nvidiactl:{err}"))?;
    // The Python daemon keeps /dev/nvidia0 open for the duration of the call.
    let _dev = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(Path::new("/dev/nvidia0"))
        .ok();
    let fd = ctl.as_raw_fd();

    let (status, handle) = alloc(fd, 0, 0, 0, NV01_ROOT_CLIENT, None);
    let h_root = if status == 0 && handle != 0 {
        handle
    } else {
        let mut params = [0u8; 120];
        put_u32(&mut params, 4, std::process::id());
        params[8..21].copy_from_slice(b"gigamate_usbc");
        let (status, handle) = alloc(fd, 0, 0, 0, NV01_ROOT_CLIENT, Some(&mut params));
        if status != 0 || handle == 0 {
            return Err(format!("nvrm_root_alloc:0x{status:x}"));
        }
        handle
    };

    let mut p80 = [0u8; 56];
    let (mut status, _) = alloc(fd, h_root, h_root, H_DEVICE, NV01_DEVICE_0, Some(&mut p80));
    if status != 0 {
        attach_gpu(fd);
        let (retry, _) = alloc(fd, h_root, h_root, H_DEVICE, NV01_DEVICE_0, Some(&mut p80));
        status = retry;
    }
    if status != 0 {
        free(fd, 0, 0, h_root);
        return Err(format!("nvrm_dev_alloc:0x{status:x}"));
    }

    let mut p2080 = [0u8; 4];
    let (status, _) = alloc(
        fd,
        h_root,
        H_DEVICE,
        H_SUBDEVICE,
        NV20_SUBDEVICE_0,
        Some(&mut p2080),
    );
    if status != 0 {
        free(fd, h_root, h_root, H_DEVICE);
        free(fd, 0, 0, h_root);
        return Err(format!("nvrm_subdev_alloc:0x{status:x}"));
    }

    let mut param = (state as u32).to_le_bytes();
    let mut ctrl = [0u8; 32];
    put_u32(&mut ctrl, 0, h_root);
    put_u32(&mut ctrl, 4, H_SUBDEVICE);
    put_u32(&mut ctrl, 8, CMD_SET_AUX_POWER_STATE);
    put_u64(&mut ctrl, 16, param.as_mut_ptr() as u64);
    put_u32(&mut ctrl, 24, param.len() as u32);
    unsafe {
        ioctl(fd, iowr(ESC_RM_CONTROL, ctrl.len()), ctrl.as_mut_ptr());
    }
    let ctrl_status = get_u32(&ctrl, 28);

    free(fd, h_root, H_DEVICE, H_SUBDEVICE);
    free(fd, h_root, h_root, H_DEVICE);
    free(fd, 0, 0, h_root);

    if ctrl_status != 0 {
        return Err(format!("nvrm_ctrl_status:0x{ctrl_status:x}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_out_of_range_states() {
        assert!(set_aux_power_state(5).is_err());
        assert!(set_aux_power_state(-1).is_err());
    }

    #[test]
    fn ioctl_encoding_matches_python() {
        // _IOWR('F', 0x2B, 32)
        assert_eq!(iowr(ESC_RM_ALLOC, 32), 0xC020_462B);
        assert_eq!(iowr(ESC_RM_CONTROL, 32), 0xC020_462A);
    }
}
