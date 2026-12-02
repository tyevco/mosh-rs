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

//! A minimal line-oriented "shell" for testing the Windows mosh-server's
//! pseudoconsole: prints `conpty-echo ready`, then a `> ` prompt, and for
//! each line typed prints `echo: <line>`; `exit N` exits with status N.
//!
//! On Windows it opens `CONIN$` and `CONOUT$` itself instead of using its
//! standard handles. Under Wine 9 a program started in a pseudoconsole gets
//! the standard handles its parent passed (Wine's `init_console` does not
//! fill them on that path, unlike Windows), so a real shell such as cmd.exe
//! reads end of file at once there; this program still works, which lets
//! the server, ConPTY and network paths be exercised under Wine. Elsewhere
//! it uses stdin and stdout.

use std::io::{BufRead, BufReader, Write};

fn main() {
    #[cfg(windows)]
    let (input, mut output) = {
        let open = |name: &str| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(name)
                .unwrap_or_else(|e| {
                    eprintln!("conpty-echo: {name}: {e}");
                    std::process::exit(2);
                })
        };
        (open("CONIN$"), open("CONOUT$"))
    };
    #[cfg(not(windows))]
    let (input, mut output) = (std::io::stdin(), std::io::stdout());

    let _ = write!(output, "conpty-echo ready\r\n> ");
    let _ = output.flush();
    for line in BufReader::new(input).lines() {
        let Ok(line) = line else { break };
        let line = line.trim_end_matches('\r');
        if let Some(code) = line.strip_prefix("exit ") {
            std::process::exit(code.trim().parse().unwrap_or(1));
        }
        let _ = write!(output, "echo: {line}\r\n> ");
        let _ = output.flush();
    }
}
