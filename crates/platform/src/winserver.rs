// Mosh: the mobile shell
// Copyright 2012 Keith Winstein
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.
//
// In addition, as a special exception, the copyright holders give
// permission to link the code of portions of this program with the
// OpenSSL library under certain conditions as described in each
// individual source file, and distribute linked combinations including
// the two.
//
// You must obey the GNU General Public License in all respects for all
// of the code used other than OpenSSL. If you modify file(s) with this
// exception, you may extend this exception to your version of the
// file(s), but you are not obligated to do so. If you do not wish to do
// so, delete this exception statement from your version. If you delete
// this exception statement from all source files in the program, then
// also delete it here.
//
// Ported from: upstream/src/frontend/mosh-server.cc (the system calls it
// makes directly: fork, isatty, the /dev/null redirect, getpwuid's shell and
// home directory), with no direct upstream equivalent: the Windows half of
// `server.rs`, following PLAN section 7.1. Windows only.

//! System calls that only the Windows mosh-server makes: the Windows
//! counterparts of `server.rs`. Each is a plain wrapper; the order of the
//! calls stays in `mosh::server`, as upstream.
//!
//! `fork()` has no Windows equivalent. Upstream forks after printing
//! `MOSH CONNECT`, and the parent exits so ssh can close the session while
//! the child keeps running. On Windows the first `mosh-server` process
//! (the one ssh started) instead starts a second copy of itself with the
//! same arguments, detached from the ssh session (`spawn_detached`). The
//! copy runs the whole server. Its standard output and error are two pipes
//! that the first process copies to its own until the copy points them at
//! NUL (upstream's /dev/null redirect), then prints upstream's banner and
//! `[mosh-server detached, pid = N]` and exits. The copy knows it is the
//! copy from `FOREGROUND_VARIABLE`, which a user can also set to run the
//! server in the foreground for debugging.
//!
//! Windows OpenSSH puts every process of a session in a job object that is
//! killed when the session closes. Since Win32-OpenSSH 7.6.0.0p1 the job
//! allows breakaway (PowerShell/Win32-OpenSSH issue #1032), so the copy is
//! created with `CREATE_BREAKAWAY_FROM_JOB`. When a job refuses breakaway,
//! the copy is started inside the job and a warning says the session may
//! end with the ssh connection. Nothing is elevated and no service is used:
//! the copy runs with the same token as the process ssh started.
//!
//! Two things the ssh bootstrap needs on Windows and nowhere else:
//! `PAINT_PAUSE` (the `MOSH CONNECT` line through ConPTY's redraws under
//! `ssh -t`) and `args` (mosh.pl's single quotes, which cmd.exe passes on).

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

use windows_sys::Win32::Foundation::{
    CloseHandle, SetHandleInformation, ERROR_ACCESS_DENIED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{
    GetConsoleMode, GetStdHandle, SetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Environment::GetCommandLineW;
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, WaitForSingleObject, CREATE_BREAKAWAY_FROM_JOB,
    CREATE_UNICODE_ENVIRONMENT, DETACHED_PROCESS, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use crate::conpty::{command_line, AttributeList};

/// Set (to any value) in the environment of the detached copy, which then
/// runs the server in its own process instead of starting another copy.
/// Removed from the environment before the shell starts.
pub const FOREGROUND_VARIABLE: &str = "MOSH_SERVER_FOREGROUND";

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// `isatty( fd )` for the standard handle `which` (`STD_INPUT_HANDLE`
/// etc.): whether it is a console. Under Windows OpenSSH with a pty
/// (`ssh -t`) the remote command runs in a pseudoconsole, so this is true.
fn is_console(which: STD_HANDLE) -> bool {
    // SAFETY: plain calls; GetConsoleMode only writes the out pointer.
    unsafe {
        let h = GetStdHandle(which);
        let mut mode = 0;
        !h.is_null() && h != INVALID_HANDLE_VALUE && GetConsoleMode(h, &mut mode) != 0
    }
}

/// `isatty( STDIN_FILENO )`.
pub fn stdin_is_console() -> bool {
    is_console(STD_INPUT_HANDLE)
}

/// `isatty( STDOUT_FILENO )`.
pub fn stdout_is_console() -> bool {
    is_console(STD_OUTPUT_HANDLE)
}

/// How long to wait after each line written to a console when the line
/// must reach the other end as written. Under `ssh -t`, Windows OpenSSH runs
/// the command in a pseudoconsole, and ConPTY does not forward the bytes: it
/// redraws the screen, at most about once per 16 ms. One redraw covering
/// several lines moves the cursor over blank lines with `CSI row;1H`
/// instead of newlines, and the first redraw also starts with ConPTY's own
/// mode, clear-screen and title sequences. mosh.pl finds the `MOSH CONNECT`
/// line only at the start of a line and with nothing but white space after
/// the key, so the first process writes each line before and including it on
/// its own and waits this long after each: every redraw then moves the
/// cursor down one line, which ConPTY sends as `\r\n` (PLAN 7.1). 10 ms
/// already worked in 40 of 40 runs on Windows 11; this leaves a margin.
pub const PAINT_PAUSE: std::time::Duration = std::time::Duration::from_millis(50);

/// The arguments after the program name, as `std::env::args_os` gives them,
/// except when the command line is in the quoting mosh.pl uses. mosh.pl asks
/// ssh to run `mosh-server 'new' '-c' '256' ...`: every argument in POSIX
/// single quotes, with `'\''` for a quote inside one. A POSIX shell or
/// PowerShell removes those quotes, but cmd.exe, Windows OpenSSH's default
/// shell, passes them on. A command line whose first argument is `'new'`,
/// quotes included, is decoded with the POSIX rules mosh.pl's `shell_quote`
/// relies on: white space separates words, `'...'` is literal, and outside
/// quotes `\` takes the next character literally. Nobody types `'new'` with
/// the quotes, so every other command line keeps the usual Windows rules.
pub fn args() -> Vec<OsString> {
    // SAFETY: GetCommandLineW returns a pointer to the process's command
    // line, NUL-terminated and valid for the life of the process.
    let raw = unsafe {
        let p = GetCommandLineW();
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        std::slice::from_raw_parts(p, n).to_vec()
    };
    decode_mosh_pl_command_line(&raw)
        .unwrap_or_else(|| std::env::args_os().skip(1).collect::<Vec<_>>())
}

/// `args` for a given command line: None unless it is in mosh.pl's quoting.
fn decode_mosh_pl_command_line(raw: &[u16]) -> Option<Vec<OsString>> {
    let space = |c: u16| c == u16::from(b' ') || c == u16::from(b'\t');
    /* the program name, by the Windows rules: quoted, or up to white space */
    let mut i = 0;
    if raw.first() == Some(&u16::from(b'"')) {
        i = 1 + raw[1..].iter().position(|&c| c == u16::from(b'"'))? + 1;
    } else {
        while i < raw.len() && !space(raw[i]) {
            i += 1;
        }
    }
    while i < raw.len() && space(raw[i]) {
        i += 1;
    }
    let rest = &raw[i..];
    let first: Vec<u16> = "'new'".encode_utf16().collect();
    if !rest.starts_with(&first) || rest.get(first.len()).is_some_and(|&c| !space(c)) {
        return None;
    }
    let mut words = Vec::new();
    let mut word: Option<Vec<u16>> = None;
    let mut j = 0;
    while j < rest.len() {
        let c = rest[j];
        if space(c) {
            words.extend(word.take().map(|w| OsString::from_wide(&w)));
        } else if c == u16::from(b'\'') {
            let end = j + 1 + rest[j + 1..].iter().position(|&c| c == u16::from(b'\''))?;
            word.get_or_insert_with(Vec::new)
                .extend_from_slice(&rest[j + 1..end]);
            j = end;
        } else if c == u16::from(b'\\') && j + 1 < rest.len() {
            word.get_or_insert_with(Vec::new).push(rest[j + 1]);
            j += 1;
        } else {
            word.get_or_insert_with(Vec::new).push(c);
        }
        j += 1;
    }
    words.extend(word.map(|w| OsString::from_wide(&w)));
    Some(words)
}

/// The Windows counterpart of the login shell from `getpwuid`: the shell
/// Windows OpenSSH itself would start, `DefaultShell` under
/// `HKLM\SOFTWARE\OpenSSH`, else `%COMSPEC%`, else `cmd.exe` (OpenSSH's own
/// default). PLAN section 7.1.
pub fn default_shell() -> OsString {
    let key = wide(OsStr::new("SOFTWARE\\OpenSSH"));
    let value = wide(OsStr::new("DefaultShell"));
    let mut buf = [0u16; 1024];
    let mut size = std::mem::size_of_val(&buf) as u32;
    // SAFETY: key and value are NUL-terminated; buf has `size` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status == 0 {
        let units = (size as usize / 2).min(buf.len());
        let s: Vec<u16> = buf[..units]
            .iter()
            .copied()
            .take_while(|&c| c != 0)
            .collect();
        if !s.is_empty() {
            return OsString::from_wide(&s);
        }
    }
    match std::env::var_os("COMSPEC") {
        Some(comspec) if !comspec.is_empty() => comspec,
        _ => OsString::from("cmd.exe"),
    }
}

/// The Windows counterpart of `$HOME` / `pw_dir`: `%USERPROFILE%`.
pub fn home_dir() -> Option<OsString> {
    std::env::var_os("USERPROFILE").filter(|h| !h.is_empty())
}

/// mosh-server.cc lines 496-513 on Windows: point stdin, stdout and stderr
/// at NUL and close the handles they had, so a parent reading them (ssh, or
/// the first mosh-server process) sees end of file.
pub fn redirect_stdio_to_nul() -> Result<(), (&'static str, io::Error)> {
    let nul = wide(OsStr::new("NUL"));
    // SAFETY: nul is NUL-terminated; the result is checked.
    let h = unsafe {
        CreateFileW(
            nul.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(("open", io::Error::last_os_error()));
    }
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: the old standard handle belongs to this process (inherited
        // or opened at startup) and nothing else in mosh-server holds it:
        // Rust's stdio looks the handle up on every call, so after
        // SetStdHandle nothing uses the old value again.
        unsafe {
            let old = GetStdHandle(which);
            if SetStdHandle(which, h) == 0 {
                return Err(("dup2", io::Error::last_os_error()));
            }
            if !old.is_null() && old != INVALID_HANDLE_VALUE && old != h {
                CloseHandle(old);
            }
        }
    }
    /* `h` stays open as the three standard handles, as nullfd's dup2 copies do. */
    Ok(())
}

/// The first process's view of the detached copy.
pub struct Detached {
    process: OwnedHandle,
    /// Process id of the copy.
    pub pid: u32,
    /// Whether the copy left the ssh session's job object.
    pub broke_away: bool,
    stdout: Option<OwnedHandle>,
    stderr: Option<OwnedHandle>,
}

/// `CreatePipe` with an inheritable write end and a private read end.
fn inheritable_write_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read: HANDLE = std::ptr::null_mut();
    let mut write: HANDLE = std::ptr::null_mut();
    let sa = windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<windows_sys::Win32::Security::SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    // SAFETY: valid out pointers and attributes.
    if unsafe { CreatePipe(&mut read, &mut write, &sa, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both handles were just created and nothing else owns them.
    let (read, write) = unsafe {
        (
            OwnedHandle::from_raw_handle(read as RawHandle),
            OwnedHandle::from_raw_handle(write as RawHandle),
        )
    };
    // SAFETY: a valid handle; clears inheritance on the end we keep.
    if unsafe { SetHandleInformation(read.as_raw_handle() as HANDLE, HANDLE_FLAG_INHERIT, 0) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((read, write))
}

/// Start this executable again with `args` (argv without argv[0]) and
/// `FOREGROUND_VARIABLE` set, detached from the console and, where the job
/// allows it, from the ssh session's job object. The copy inherits exactly
/// two handles, the write ends of its stdout and stderr pipes (no socket,
/// no console, nothing of ssh's).
pub fn spawn_detached(args: &[OsString]) -> io::Result<Detached> {
    let exe = std::env::current_exe()?;
    let mut argv = vec![exe.clone().into_os_string()];
    argv.extend_from_slice(args);

    let (stdout_read, stdout_write) = inheritable_write_pipe()?;
    let (stderr_read, stderr_write) = inheritable_write_pipe()?;
    let inherit: [HANDLE; 2] = [
        stdout_write.as_raw_handle() as HANDLE,
        stderr_write.as_raw_handle() as HANDLE,
    ];

    /* The copy inherits this process's environment; set the marker while
    this process is still single-threaded, and take it out again after. */
    std::env::set_var(FOREGROUND_VARIABLE, "1");

    let exe_w = wide(exe.as_os_str());
    let mut result = Err(io::Error::from(io::ErrorKind::Other));
    for flags in [
        DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB,
        DETACHED_PROCESS,
    ] {
        let mut attributes = AttributeList::new(1)?;
        // SAFETY: `inherit` holds two valid inheritable handles and outlives
        // the attribute list.
        unsafe {
            attributes.set(
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                inherit.as_ptr().cast(),
                std::mem::size_of_val(&inherit),
            )?
        };
        // SAFETY: zeroed is a valid STARTUPINFOEXW; the fields used are set below.
        let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = std::ptr::null_mut();
        si.StartupInfo.hStdOutput = inherit[0];
        si.StartupInfo.hStdError = inherit[1];
        si.lpAttributeList = attributes.as_ptr();

        let mut cmd = wide(&command_line(&argv));
        // SAFETY: zeroed is a valid PROCESS_INFORMATION; filled on success.
        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: exe_w and cmd are NUL-terminated (cmd writable); si and
        // its attribute list are valid; handle inheritance is limited to the
        // list.
        let ok = unsafe {
            CreateProcessW(
                exe_w.as_ptr(),
                cmd.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                flags | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                std::ptr::null(),
                std::ptr::null(),
                &si.StartupInfo,
                &mut pi,
            )
        };
        if ok != 0 {
            // SAFETY: both handles were just returned and are owned by nobody else.
            let process = unsafe { OwnedHandle::from_raw_handle(pi.hProcess as RawHandle) };
            drop(unsafe { OwnedHandle::from_raw_handle(pi.hThread as RawHandle) });
            result = Ok(Detached {
                process,
                pid: pi.dwProcessId,
                broke_away: flags & CREATE_BREAKAWAY_FROM_JOB != 0,
                stdout: Some(stdout_read),
                stderr: Some(stderr_read),
            });
            break;
        }
        let e = io::Error::last_os_error();
        /* Only a job that refuses breakaway gets the second try. */
        let refused = e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
        result = Err(e);
        if !(refused && flags & CREATE_BREAKAWAY_FROM_JOB != 0) {
            break;
        }
    }
    std::env::remove_var(FOREGROUND_VARIABLE);
    /* Our copies of the write ends must go, or the pipes never end. */
    drop(stdout_write);
    drop(stderr_write);
    result
}

/// Copy `from` to `to` until end of file, calling `on_line` with each
/// complete line once it was written. When `painted` (`to` is a console),
/// each line is written on its own and followed by `PAINT_PAUSE`. Returns
/// everything copied.
fn copy_until_eof(
    from: OwnedHandle,
    mut to: impl Write,
    painted: bool,
    mut on_line: impl FnMut(&[u8]),
) -> Vec<u8> {
    let mut file = std::fs::File::from(from);
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match file.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let start = seen.len();
                seen.extend_from_slice(&buf[..n]);
                /* the start of the line this chunk continues */
                let mut line_start = seen[..start]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map_or(0, |i| i + 1);
                let mut written = start;
                for i in start..seen.len() {
                    if seen[i] == b'\n' {
                        let _ = to.write_all(&seen[written..=i]);
                        let _ = to.flush();
                        written = i + 1;
                        if painted {
                            std::thread::sleep(PAINT_PAUSE);
                        }
                        on_line(&seen[line_start..i]);
                        line_start = i + 1;
                    }
                }
                /* the unfinished line, for a prompt that never ends one */
                let _ = to.write_all(&seen[written..]);
                let _ = to.flush();
            }
        }
    }
    seen
}

impl Detached {
    /// Copy the copy's stdout and stderr to ours until it closes them (it
    /// detached) or exits. `on_line` sees each complete stdout line right
    /// after it was copied. Where ours is a console, lines are written one at
    /// a time with `PAINT_PAUSE` after each, so the `MOSH CONNECT` line keeps
    /// its form through ConPTY. Returns everything the copy wrote to stdout.
    pub fn relay_output(&mut self, mut on_line: impl FnMut(&[u8])) -> Vec<u8> {
        let stderr = self.stderr.take();
        let errors_painted = is_console(STD_ERROR_HANDLE);
        let errors = stderr.map(|h| {
            std::thread::spawn(move || copy_until_eof(h, io::stderr(), errors_painted, |_| {}))
        });
        let out = match self.stdout.take() {
            Some(h) => copy_until_eof(h, io::stdout(), stdout_is_console(), &mut on_line),
            None => Vec::new(),
        };
        if let Some(t) = errors {
            let _ = t.join();
        }
        out
    }

    /// Wait for the copy to exit and return its exit code.
    pub fn wait(&self) -> io::Result<u32> {
        let h = self.process.as_raw_handle() as HANDLE;
        let mut code = 0u32;
        // SAFETY: a valid process handle; code is a valid out pointer.
        unsafe {
            WaitForSingleObject(h, INFINITE);
            if GetExitCodeProcess(h, &mut code) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(code)
    }
}
