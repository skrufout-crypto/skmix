//! Sample the test process itself, never the source or the Cargo parent.
#[derive(Debug, Clone, Copy)]
pub struct Resources {
    pub rss_bytes: i64,
    pub handles: usize,
}

#[cfg(windows)]
pub struct Monitor {
    child: std::process::Child,
    output: std::io::BufReader<std::process::ChildStdout>,
}

#[cfg(windows)]
impl Monitor {
    // Keep the observer alive across all samples. Spawning PowerShell on each
    // measurement would stall the reader for several video frames.
    pub fn new() -> Self {
        use std::{io::BufReader, process::Stdio};
        let command = format!(
            "$p = Get-Process -Id {}; while ([Console]::ReadLine() -ne $null) {{ \
             $p.Refresh(); [Console]::WriteLine([string]$p.WorkingSet64 + ' ' + $p.HandleCount) }}",
            std::process::id()
        );
        let mut child = super::command("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &command])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self { child, output }
    }

    pub fn sample(&mut self) -> Resources {
        use std::io::{BufRead, Write};
        writeln!(self.child.stdin.as_mut().unwrap(), "sample").unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        let (rss, handles) = line.trim().split_once(' ').expect("monitor response");
        Resources {
            rss_bytes: rss.parse().unwrap(),
            handles: handles.parse().unwrap(),
        }
    }
}

#[cfg(windows)]
impl Drop for Monitor {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[cfg(not(windows))]
pub struct Monitor(std::path::PathBuf);

#[cfg(not(windows))]
impl Monitor {
    pub fn new() -> Self {
        Self(std::path::PathBuf::from("/proc/self"))
    }

    pub fn sample(&mut self) -> Resources {
        let status = std::fs::read_to_string(self.0.join("status")).unwrap();
        let rss = status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .unwrap();
        Resources {
            rss_bytes: rss
                .split_whitespace()
                .next()
                .unwrap()
                .parse::<i64>()
                .unwrap()
                * 1024,
            // Exclude the transient directory descriptor used for enumeration.
            handles: std::fs::read_dir(self.0.join("fd")).unwrap().count() - 1,
        }
    }
}
