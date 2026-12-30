//! Identify the sole foreground Pi and trace it to the pane's root.
use super::{Instant, EMPTY, UNKNOWN};
use std::collections::HashMap;

#[derive(Default)]
struct Terminal {
    parents: HashMap<u32, u32>,
    pi: Option<u32>,
}

pub(super) fn foreground(tty: &str, root: u32, deadline: Instant) -> Result<u32, String> {
    let mut terminal = Terminal::default();
    terminal.list(tty, deadline)?;
    let pid = terminal.pi.ok_or(EMPTY)?;
    let mut p = pid;
    while p != root {
        p = terminal.parents.remove(&p).ok_or(UNKNOWN)?;
    }
    Ok(pid)
}

impl Terminal {
    fn candidate(&mut self, pid: u32, active: bool) -> Result<(), String> {
        // Linux comm names a shell script after the script, not its
        // interpreter. A non-exec wrapper is not a second Pi.
        let image = team_agent_contract::host::process::process_executable_path(pid)
            .map_err(|_| UNKNOWN)?;
        match image.file_name().and_then(|s| s.to_str()) {
            Some("node" | "pi" | "bun") => {}
            #[cfg(target_os = "linux")]
            Some("bash" | "sh" | "dash" | "zsh" | "fish" | "ksh") => return Ok(()),
            _ => return Err(UNKNOWN.into()),
        }
        if self.pi.is_some() || !active {
            return Err(UNKNOWN.into());
        }
        self.pi = Some(pid);
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    fn list(&mut self, tty: &str, deadline: Instant) -> Result<(), String> {
        let term = tty.strip_prefix("/dev/").ok_or(UNKNOWN)?;
        let list = super::output(
            super::Command::new("ps").args([
                "-ww",
                "-t",
                term,
                "-o",
                "pid=,ppid=,pgid=,tpgid=,stat=,comm=",
            ]),
            deadline,
        )?;
        for line in list.lines() {
            let mut parts = line.split_whitespace();
            let mut number = || parts.next()?.parse::<u32>().ok();
            let (pid, parent, group, fg) = (
                number().ok_or(UNKNOWN)?,
                number().ok_or(UNKNOWN)?,
                number(),
                number(),
            );
            let status = parts.next().ok_or(UNKNOWN)?;
            self.parents.insert(pid, parent);
            if parts.next() == Some("pi") {
                let active = group.is_some() && group == fg && !status.starts_with(['T', 'Z']);
                self.candidate(pid, active)?;
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{Instant, Terminal, UNKNOWN};
    use std::ffi::CStr;
    use std::mem::{size_of, MaybeUninit};
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::ptr::null_mut;

    const SSTOP: u32 = 4;
    const SZOMB: u32 = 5;

    fn sysctl(mib: &mut [i32]) -> Option<Vec<u8>> {
        let mut len = 0;
        let count = mib.len() as u32;
        // SAFETY: the first call requests the size only. The second gets
        // exactly that much writable space, and neither writes a new value.
        let name = mib.as_mut_ptr();
        let rc = unsafe { libc::sysctl(name, count, null_mut(), &mut len, null_mut(), 0) };
        if rc != 0 || len == 0 {
            return None;
        }
        let mut bytes = vec![0u8; len];
        let out = bytes.as_mut_ptr().cast();
        let rc = unsafe { libc::sysctl(name, count, out, &mut len, null_mut(), 0) };
        if rc != 0 || len > bytes.len() {
            return None;
        }
        bytes.truncate(len);
        Some(bytes)
    }

    // Pi updates its title, while the kernel still calls the image "node".
    // Skip the saved executable and its padding. Nothing after argv[0] is
    // trusted as an argument (the tail can contain environment strings).
    fn pi_title(pid: i32) -> Option<bool> {
        let args = sysctl(&mut [libc::CTL_KERN, libc::KERN_PROCARGS2, pid])?;
        let (argc, data) = args.split_first_chunk::<4>()?;
        if i32::from_ne_bytes(*argc) < 1 {
            return None;
        }
        let data = &data[data.iter().position(|&b| b == 0)?..];
        let start = data.iter().position(|&b| b != 0)?;
        let title = CStr::from_bytes_until_nul(&data[start..]).ok()?.to_bytes();
        let word = title.split(u8::is_ascii_whitespace).find(|w| !w.is_empty());
        Some(word == Some(b"pi".as_slice()))
    }

    fn info(pid: i32) -> std::io::Result<libc::proc_bsdinfo> {
        let mut buf = MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = size_of::<libc::proc_bsdinfo>() as i32;
        // SAFETY: the kernel receives a correctly sized and aligned buffer.
        let read = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, buf.as_mut_ptr().cast(), size)
        };
        if read <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        if read != size {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        // SAFETY: only a complete native record reaches this point.
        Ok(unsafe { buf.assume_init() })
    }

    impl Terminal {
        pub(super) fn list(&mut self, tty: &str, deadline: Instant) -> Result<(), String> {
            tty.strip_prefix("/dev/").ok_or(UNKNOWN)?;
            let metadata = std::fs::metadata(tty).map_err(|_| UNKNOWN)?;
            if !metadata.file_type().is_char_device() {
                return Err(UNKNOWN.into());
            }
            let dev = metadata.rdev() as i32;
            let bytes = sysctl(&mut [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_TTY, dev])
                .ok_or(UNKNOWN)?;
            // Darwin LP64 kinfo_proc (extern_proc + eproc). libc lacks this
            // type. Check the stride and tty, and cross-check the pid and
            // parent offsets against the independent proc_bsdinfo result.
            let (rows, tail) = bytes.as_chunks::<648>();
            if rows.is_empty() || !tail.is_empty() {
                return Err(UNKNOWN.into());
            }
            for row in rows {
                let field = |i| i32::from_ne_bytes(row[i..i + 4].try_into().unwrap());
                let status = u32::from(row[36]); // p_stat
                let pid = field(40); // p_pid
                let parent = field(560); // e_ppid
                let tty = field(572); // e_tdev
                if Instant::now() >= deadline
                    || pid <= 0
                    || parent < 0
                    || tty != dev
                    || !(1..=SZOMB).contains(&status)
                {
                    return Err(UNKNOWN.into());
                }
                // Keep every link, including ancestors owned by another user.
                self.parents.insert(pid as u32, parent as u32);
                if status == SZOMB {
                    continue;
                }
                let title = pi_title(pid);
                let bsd = match info(pid) {
                    Ok(bsd) if bsd.pbi_status == SZOMB => continue,
                    Ok(bsd) => Some(bsd),
                    Err(e) if e.raw_os_error() == Some(libc::ESRCH) => continue,
                    Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EACCES)) => None,
                    Err(_) => return Err(UNKNOWN.into()),
                };
                let comm = CStr::from_bytes_until_nul(&row[243..260]).map_err(|_| UNKNOWN)?;
                if let Some(b) = &bsd {
                    let short = b.pbi_comm.map(|c| c as u8);
                    let name = short.split(|&c| c == 0).next().unwrap_or_default();
                    if b.pbi_pid != pid as u32
                        || b.pbi_ppid != parent as u32
                        || b.e_tdev != dev as u32
                        || !comm.to_bytes().starts_with(name)
                    {
                        return Err(UNKNOWN.into());
                    }
                }
                match title {
                    Some(true) => {
                        let b = bsd.ok_or(UNKNOWN)?;
                        let active = status != SSTOP
                            && b.pbi_status != SSTOP
                            && b.pbi_pgid != 0
                            && b.pbi_pgid == b.e_tpgid;
                        self.candidate(b.pbi_pid, active)?;
                    }
                    None if matches!(comm.to_bytes(), b"node" | b"pi" | b"bun") => {
                        return Err(UNKNOWN.into());
                    }
                    Some(false) | None => {}
                }
            }
            Ok(())
        }
    }
}
