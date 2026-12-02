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
// Ported from: (none; test tool for the Windows mosh-server, PLAN 7.1)

//! `conpty-capture OUTFILE SECONDS COMMAND...`: run COMMAND in an 80x24
//! pseudoconsole, the way Windows OpenSSH runs a remote command when the
//! client asks for a pty (`ssh -t`, which the mosh launcher does), and write
//! the bytes the pseudoconsole produces to OUTFILE unchanged, until the
//! command has exited and the output has ended, or SECONDS have passed.
//! Used to check that the `MOSH CONNECT` line survives ConPTY's rendering in
//! the form mosh.pl's pattern needs. Windows only; elsewhere it exits 2.

#[cfg(windows)]
fn main() {
    use std::io::Write;

    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.len() < 4 {
        eprintln!("usage: conpty-capture OUTFILE SECONDS COMMAND...");
        std::process::exit(2);
    }
    let seconds: u64 = args[2].to_string_lossy().parse().unwrap_or(15);
    let mut out = std::fs::File::create(&args[1]).unwrap_or_else(|e| {
        eprintln!("conpty-capture: {}: {e}", args[1].to_string_lossy());
        std::process::exit(2);
    });
    let pty = mosh_platform::conpty::ConPty::spawn(&args[3..], 80, 24).unwrap_or_else(|e| {
        eprintln!("conpty-capture: spawn: {e}");
        std::process::exit(2);
    });
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(seconds));
        eprintln!("conpty-capture: timed out after {seconds} s");
        std::process::exit(3);
    });
    if let Err(e) = pty.release() {
        eprintln!("conpty-capture: release: {e}");
        std::process::exit(2);
    }
    let mut buf = [0u8; 16384];
    loop {
        match pty.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let _ = out.write_all(&buf[..n]);
                let _ = out.flush();
            }
        }
    }
    eprintln!("conpty-capture: program exit code {:?}", pty.exit_code());
}

#[cfg(not(windows))]
fn main() {
    eprintln!("conpty-capture is Windows only");
    std::process::exit(2);
}
