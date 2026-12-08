//! Process identity for the reaper.
//!
//! A starttime only has to stay stable for one process on one OS, so a reused
//! pid does not compare equal.

#[cfg(target_os = "linux")]
use std::fs;

#[cfg(target_os = "linux")]
pub(crate) fn read_starttime(pid: u32) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let end = text.rfind(')')?;
    let fields: Vec<&str> = text[end + 1..].split_whitespace().collect();
    // Field 22 of `/proc/pid/stat`. `comm` may contain spaces, so count after `)`.
    fields.get(19).map(|value| (*value).to_string())
}

#[cfg(target_os = "linux")]
pub(crate) fn read_pgrp(pid: u32) -> Option<i64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let end = text.rfind(')')?;
    let fields: Vec<&str> = text[end + 1..].split_whitespace().collect();
    // Field 5, the third field after `comm`.
    fields.get(2)?.parse().ok()
}

/// The pid still has a `/proc` directory, including a zombie that has not been reaped.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn pid_visible(pid: i64) -> bool {
    if pid <= 0 || pid > i64::from(u32::MAX) {
        return false;
    }
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Sleeping, running, or disk-sleep. A zombie has been signaled and not reaped.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn still_running(pid: i64) -> bool {
    let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(end) = text.rfind(')') else {
        return false;
    };
    let state = text[end + 1..]
        .split_whitespace()
        .next()
        .and_then(|state| state.chars().next());
    matches!(state, Some('S') | Some('R') | Some('D'))
}

/// Pids in `pgid` when every member is a zombie. `None` when a live member
/// was seen, or when no member was seen. `kill(-pgid, 0)` still succeeds for
/// a zombie, and on some kernels it returns `EPERM`, so the group looks busy
/// until this scan says otherwise.
#[cfg(target_os = "linux")]
pub(crate) fn zombie_group(pgid: i64) -> Option<Vec<i64>> {
    if pgid <= 1 {
        return None;
    }
    let entries = fs::read_dir("/proc").ok()?;
    let mut zombies = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<i64>() else {
            continue;
        };
        if pid <= 0 {
            continue;
        }
        let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(end) = text.rfind(')') else {
            continue;
        };
        let mut fields = text[end + 1..].split_whitespace();
        let state = fields.next().unwrap_or("");
        let _ppid = fields.next();
        let Some(member) = fields.next().and_then(|value| value.parse::<i64>().ok()) else {
            continue;
        };
        if member != pgid {
            continue;
        }
        if state != "Z" {
            return None;
        }
        zombies.push(pid);
    }
    if zombies.is_empty() { None } else { Some(zombies) }
}

/// Gone, or a zombie that still occupies the pid until the parent waits.
#[cfg(target_os = "linux")]
pub(crate) fn leader_dead(pid: i64) -> bool {
    let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return true;
    };
    let Some(end) = text.rfind(')') else {
        return true;
    };
    matches!(text[end + 1..].split_whitespace().next(), Some("Z") | None)
}

// macOS `proc_bsdinfo.pbi_status` uses the xnu `p_stat` values.
#[cfg(target_os = "macos")]
const SRUN: u32 = 2;
#[cfg(target_os = "macos")]
const SSLEEP: u32 = 3;
#[cfg(target_os = "macos")]
const SZOMB: u32 = 5;

/// `arg == 0` does not search the zombie list, so a zombie looks absent.
/// That matches the Linux reaper treating state `Z` as dead. A nonzero `arg`
/// is how a test sees an unreaped zombie.
#[cfg(target_os = "macos")]
fn bsdinfo(pid: u32, arg: u64) -> Option<libc::proc_bsdinfo> {
    if pid == 0 {
        return None;
    }
    let mut info = libc::proc_bsdinfo::default();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            arg,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            size,
        )
    };
    if n < size {
        return None;
    }
    Some(info)
}

#[cfg(target_os = "macos")]
pub(crate) fn read_starttime(pid: u32) -> Option<String> {
    let info = bsdinfo(pid, 0)?;
    if info.pbi_status == SZOMB {
        return None;
    }
    Some(format!(
        "{}.{:06}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    ))
}

#[cfg(target_os = "macos")]
pub(crate) fn read_pgrp(pid: u32) -> Option<i64> {
    let info = bsdinfo(pid, 0)?;
    if info.pbi_status == SZOMB || info.pbi_pgid == 0 {
        return None;
    }
    Some(i64::from(info.pbi_pgid))
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn pid_visible(pid: i64) -> bool {
    if pid <= 0 || pid > i64::from(u32::MAX) {
        return false;
    }
    bsdinfo(pid as u32, 1).is_some()
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn still_running(pid: i64) -> bool {
    if pid <= 0 || pid > i64::from(u32::MAX) {
        return false;
    }
    let Some(info) = bsdinfo(pid as u32, 0) else {
        return false;
    };
    matches!(info.pbi_status, SRUN | SSLEEP)
}

/// Pids in `pgid` when every member is a zombie. `None` when a live member
/// was seen, or when no member was seen.
#[cfg(target_os = "macos")]
pub(crate) fn zombie_group(pgid: i64) -> Option<Vec<i64>> {
    if pgid <= 1 || pgid > i64::from(i32::MAX) {
        return None;
    }
    let mut count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return None;
    }
    let mut pids = vec![0i32; count as usize + 32];
    let bytes = (pids.len() * std::mem::size_of::<i32>()) as i32;
    count = unsafe { libc::proc_listallpids(pids.as_mut_ptr() as *mut libc::c_void, bytes) };
    if count <= 0 {
        return None;
    }
    let mut zombies = Vec::new();
    for pid in pids.into_iter().take(count as usize) {
        if pid <= 0 {
            continue;
        }
        let Some(info) = bsdinfo(pid as u32, 1) else {
            continue;
        };
        if i64::from(info.pbi_pgid) != pgid {
            continue;
        }
        if info.pbi_status != SZOMB {
            return None;
        }
        zombies.push(i64::from(pid));
    }
    if zombies.is_empty() { None } else { Some(zombies) }
}

#[cfg(target_os = "macos")]
pub(crate) fn leader_dead(pid: i64) -> bool {
    if pid <= 0 || pid > i64::from(u32::MAX) {
        return true;
    }
    match bsdinfo(pid as u32, 0) {
        None => true,
        Some(info) => info.pbi_status == SZOMB,
    }
}
