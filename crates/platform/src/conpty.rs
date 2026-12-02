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
// Ported from: upstream/src/frontend/mosh-server.cc (the forkpty, the
// TIOCSWINSZ resize and the read/write of the pty master), with no direct
// upstream equivalent: the Windows half of `pty.rs`, following PLAN
// section 7.1. Windows only.

//! Pseudoconsole (ConPTY) for the Windows mosh-server: the Windows
//! counterpart of `pty.rs`. Upstream's `forkpty` + `execvp` become
//! `CreatePseudoConsole` + `CreateProcessW` with
//! `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`; `TIOCSWINSZ` becomes
//! `ResizePseudoConsole`; reads and writes of the pty master become reads
//! of the ConPTY output pipe and writes to its input pipe.
//!
//! Three things differ from a pty master, and this module hides them:
//!
//! - `Select` on Windows polls sockets only (WSAPoll), so a thread reads
//!   the output pipe and forwards the bytes over a loopback TCP connection
//!   whose receiving end is what the server polls, as the Windows client
//!   does for console input (`tty.rs`). The thread blocks while the socket
//!   buffer is full, so a program printing faster than the network drains
//!   is slowed down rather than buffered without bound.
//! - The output pipe does not reach end of file when the program exits
//!   (conhost keeps it open until `ClosePseudoConsole`). A second thread
//!   waits for the process and then closes the pseudoconsole, so the reader
//!   sees end of file, as a pty master reads EOF/EIO once the slave closes.
//! - The program starts suspended and runs only after `release`, which is
//!   how upstream's child waits on a pipe until the first client packet.
//!
//! `ClosePseudoConsole` may wait until conhost has written its last output
//! (before Windows 11 24H2), so the reader thread keeps draining the pipe
//! even after the socket's receiving end is gone.

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, AsRawSocket, FromRawHandle, OwnedHandle, RawHandle};
use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, S_OK};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Console::{
    ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, SetConsoleCtrlHandler, COORD,
    HPCON,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, ResumeThread, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use crate::tty::Fd;

/// The pseudoconsole handle, shared with the thread that closes it when the
/// program exits. 0 once closed.
struct Console(Mutex<HPCON>);

impl Console {
    /// `ClosePseudoConsole` once, from whichever side gets here first.
    fn close(&self) {
        let mut hpcon = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if *hpcon != 0 {
            // SAFETY: hpcon came from a successful CreatePseudoConsole and is
            // closed exactly once (it is zeroed under the lock).
            unsafe { ClosePseudoConsole(*hpcon) };
            *hpcon = 0;
        }
    }
}

/// A program running in a pseudoconsole: the Windows "pty master".
pub struct ConPty {
    console: Arc<Console>,
    /// Write end of the pseudoconsole's input pipe.
    input: OwnedHandle,
    /// Receiving end of the loopback connection the output thread feeds.
    output: TcpStream,
    process: Arc<OwnedHandle>,
    /// Main thread of the program, until `release` resumes it.
    thread: Mutex<Option<OwnedHandle>>,
    pid: u32,
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

/// `CreatePipe`: (read end, write end), neither inheritable.
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read: HANDLE = std::ptr::null_mut();
    let mut write: HANDLE = std::ptr::null_mut();
    // SAFETY: both out pointers are valid; a null SECURITY_ATTRIBUTES makes
    // the handles non-inheritable.
    if unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) } == 0 {
        return Err(last_error());
    }
    // SAFETY: both handles were just created and nothing else owns them.
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(read as RawHandle),
            OwnedHandle::from_raw_handle(write as RawHandle),
        )
    })
}

/// NUL-terminated UTF-16 copy of `s`.
fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// The command line `CreateProcessW` parses back into `argv`: each argument
/// quoted by the rules of `CommandLineToArgvW` and the C runtime
/// (`process::windows_command_line_quote`), joined by spaces.
pub fn command_line(argv: &[std::ffi::OsString]) -> std::ffi::OsString {
    let mut line = std::ffi::OsString::new();
    for (i, arg) in argv.iter().enumerate() {
        if i > 0 {
            line.push(" ");
        }
        line.push(crate::process::windows_command_line_quote(
            &arg.to_string_lossy(),
        ));
    }
    line
}

/// A `PROC_THREAD_ATTRIBUTE_LIST` with room for `count` attributes, freed
/// with `DeleteProcThreadAttributeList` on drop.
pub(crate) struct AttributeList {
    buf: Vec<usize>,
}

impl AttributeList {
    pub(crate) fn new(count: u32) -> io::Result<AttributeList> {
        let mut size: usize = 0;
        // SAFETY: the documented size query: null list, out pointer for the
        // size. It fails with ERROR_INSUFFICIENT_BUFFER, which is expected.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), count, 0, &mut size) };
        // usize elements keep the buffer pointer-aligned.
        let mut buf = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        // SAFETY: buf has at least `size` bytes.
        if unsafe {
            InitializeProcThreadAttributeList(buf.as_mut_ptr().cast(), count, 0, &mut size)
        } == 0
        {
            return Err(last_error());
        }
        Ok(AttributeList { buf })
    }

    pub(crate) fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buf.as_mut_ptr().cast()
    }

    /// `UpdateProcThreadAttribute`. The caller keeps `value` alive and
    /// unmoved until the list is dropped.
    ///
    /// # Safety
    /// `value` must point to `size` bytes valid for the given attribute and
    /// must outlive every use of the list.
    pub(crate) unsafe fn set(
        &mut self,
        attribute: u32,
        value: *const std::ffi::c_void,
        size: usize,
    ) -> io::Result<()> {
        // SAFETY: the list was initialized; the caller guarantees `value`.
        if unsafe {
            UpdateProcThreadAttribute(
                self.as_ptr(),
                0,
                attribute as usize,
                value,
                size,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(last_error());
        }
        Ok(())
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized in `new`.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

/// Two ends of a loopback TCP connection: (sending, receiving).
fn socket_pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let sender = TcpStream::connect(listener.local_addr()?)?;
    let receiver = loop {
        let (stream, peer) = listener.accept()?;
        // Ignore anything else on the machine that raced to connect.
        if peer == sender.local_addr()? {
            break stream;
        }
    };
    sender.set_nodelay(true)?;
    Ok((sender, receiver))
}

impl ConPty {
    /// `forkpty` + `execvp` for Windows: create a `cols` x `rows`
    /// pseudoconsole and start `argv` in it, suspended until `release`.
    /// The program gets the current environment and working directory;
    /// `argv[0]` is looked up by `CreateProcessW`'s rules (the application
    /// directory, the current directory, the system directories, PATH).
    pub fn spawn(argv: &[std::ffi::OsString], cols: u16, rows: u16) -> io::Result<ConPty> {
        if argv.is_empty() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let (input_read, input_write) = pipe()?;
        let (output_read, output_write) = pipe()?;

        let mut hpcon: HPCON = 0;
        let size = COORD {
            X: cols as i16, // u16 to SHORT: sizes come from the client, far below 32768.
            Y: rows as i16,
        };
        // SAFETY: both pipe handles are valid; hpcon is a valid out pointer.
        let hr = unsafe {
            CreatePseudoConsole(
                size,
                input_read.as_raw_handle() as HANDLE,
                output_write.as_raw_handle() as HANDLE,
                0,
                &mut hpcon,
            )
        };
        if hr != S_OK {
            return Err(io::Error::from_raw_os_error(hr));
        }
        let console = Arc::new(Console(Mutex::new(hpcon)));
        /* conhost has its own copies; ours would keep the pipes open after
        it exits, and the reader would never see end of file. */
        drop(input_read);
        drop(output_write);

        let mut attributes = AttributeList::new(1)?;
        // SAFETY: PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE takes the HPCON value
        // itself (not a pointer to it) with size_of::<HPCON>(), as in
        // Microsoft's "Creating a Pseudoconsole session" sample. The console
        // outlives the list.
        unsafe {
            attributes.set(
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                hpcon as *const std::ffi::c_void,
                std::mem::size_of::<HPCON>(),
            )?
        };

        // SAFETY: zeroed is a valid STARTUPINFOEXW; the fields used are set below.
        let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        /* Without this a server whose own standard handles are redirected
        (mosh-server's are NUL or pipes) can pass them to the program instead
        of the pseudoconsole. */
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        si.lpAttributeList = attributes.as_ptr();

        /* "reenable signals" (upstream's child sets SIGHUP and SIGPIPE back
        to SIG_DFL before exec): a process started with
        CREATE_NEW_PROCESS_GROUP, or by a parent that ignored Ctrl+C, ignores
        Ctrl+C, and its children inherit that, so Ctrl+C typed in the session
        would never interrupt anything. Restore normal processing; the flag
        is inherited by the program. */
        // SAFETY: a NULL handler with FALSE only clears this process's
        // ignore-Ctrl+C flag; no callback is registered.
        unsafe { SetConsoleCtrlHandler(None, 0) };

        let mut command_line = wide(&command_line(argv));
        // SAFETY: zeroed is a valid PROCESS_INFORMATION; filled on success.
        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: command_line is a writable NUL-terminated buffer, as
        // CreateProcessW requires; si and its attribute list are valid; no
        // handles are inherited (the pseudoconsole attribute carries the
        // console).
        let ok = unsafe {
            CreateProcessW(
                std::ptr::null(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                std::ptr::null(),
                std::ptr::null(),
                &si.StartupInfo,
                &mut pi,
            )
        };
        if ok == 0 {
            let e = last_error();
            console.close();
            return Err(e);
        }
        drop(attributes);
        // SAFETY: both handles were just returned by CreateProcessW and are
        // owned by nobody else.
        let (process, thread) = unsafe {
            (
                Arc::new(OwnedHandle::from_raw_handle(pi.hProcess as RawHandle)),
                OwnedHandle::from_raw_handle(pi.hThread as RawHandle),
            )
        };

        let (sender, output) = match socket_pair() {
            Ok(pair) => pair,
            Err(e) => {
                console.close();
                return Err(e);
            }
        };
        start_output_thread(output_read, sender);
        start_exit_thread(Arc::clone(&process), Arc::clone(&console));

        Ok(ConPty {
            console,
            input: input_write,
            output,
            process,
            thread: Mutex::new(Some(thread)),
            pid: pi.dwProcessId,
        })
    }

    /// Process id of the program.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Let the program run (upstream: closing the pipe the child waits on).
    pub fn release(&self) -> io::Result<()> {
        let thread = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(thread) = thread {
            // SAFETY: a valid thread handle from CreateProcessW.
            if unsafe { ResumeThread(thread.as_raw_handle() as HANDLE) } == u32::MAX {
                return Err(last_error());
            }
        }
        Ok(())
    }

    /// The socket to watch in `Select` for program output.
    pub fn fd(&self) -> Fd {
        self.output.as_raw_socket()
    }

    /// One read of program output: Ok(0) is end of file (the program
    /// exited and conhost wrote everything it had).
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.output).read(buf)
    }

    /// One write of user input to the pseudoconsole; may write less than `buf`.
    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(u32::MAX as usize) as u32;
        let mut written: u32 = 0;
        // SAFETY: buf is valid for len bytes; synchronous write.
        if unsafe {
            WriteFile(
                self.input.as_raw_handle() as HANDLE,
                buf.as_ptr(),
                len,
                &mut written,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(last_error());
        }
        Ok(written as usize)
    }

    /// `ResizePseudoConsole`, the Windows `TIOCSWINSZ`. After the program
    /// exited (pseudoconsole closed) this does nothing.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let hpcon = self.console.0.lock().unwrap_or_else(|e| e.into_inner());
        if *hpcon == 0 {
            return Ok(());
        }
        let size = COORD {
            X: cols as i16, // u16 to SHORT, as in `spawn`.
            Y: rows as i16,
        };
        // SAFETY: a live pseudoconsole handle, held under the lock.
        let hr = unsafe { ResizePseudoConsole(*hpcon, size) };
        if hr != S_OK {
            return Err(io::Error::from_raw_os_error(hr));
        }
        Ok(())
    }

    /// The program's exit code, or None while it runs.
    pub fn exit_code(&self) -> Option<u32> {
        let mut code: u32 = 0;
        // SAFETY: a valid process handle; code is a valid out pointer.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle() as HANDLE, &mut code) } == 0 {
            return None;
        }
        // STILL_ACTIVE (259) is also a possible real exit code; good enough
        // for diagnostics.
        (code != 259).then_some(code)
    }
}

impl Drop for ConPty {
    /// Upstream closes the pty master, and the shell gets SIGHUP. Closing the
    /// pseudoconsole sends the attached programs CTRL_CLOSE_EVENT, after which
    /// Windows ends them. A program never released is resumed first so it can
    /// receive that event instead of staying suspended.
    fn drop(&mut self) {
        let _ = self.release();
        self.console.close();
    }
}

/// Copy the output pipe to the loopback socket until the pipe ends. After the
/// socket's receiving end is gone, keep reading and discard, so conhost is
/// never blocked writing (see the module comment).
fn start_output_thread(output: OwnedHandle, mut sender: TcpStream) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 16384];
        let mut forwarding = true;
        loop {
            let mut n: u32 = 0;
            // SAFETY: buf is valid for its length; synchronous read on a pipe
            // this thread owns.
            if unsafe {
                ReadFile(
                    output.as_raw_handle() as HANDLE,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut n,
                    std::ptr::null_mut(),
                )
            } == 0
                || n == 0
            {
                /* ERROR_BROKEN_PIPE: conhost closed its end. Dropping the
                sender gives the server end of file. */
                break;
            }
            if forwarding && sender.write_all(&buf[..n as usize]).is_err() {
                forwarding = false;
            }
        }
    });
}

/// Wait for the program to exit, then close the pseudoconsole so its output
/// pipe ends (see the module comment).
fn start_exit_thread(process: Arc<OwnedHandle>, console: Arc<Console>) {
    std::thread::spawn(move || {
        // SAFETY: a valid process handle kept alive by the Arc.
        unsafe { WaitForSingleObject(process.as_raw_handle() as HANDLE, INFINITE) };
        console.close();
    });
}
