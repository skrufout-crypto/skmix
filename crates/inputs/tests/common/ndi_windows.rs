//! Windows counters for the test process. Keep the sampler alive so spawning
//! a PowerShell process never stalls the input or the observer mid-run.
use std::{
    io::{BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    process::{Child, ChildStdout, Command, Stdio},
};
pub struct Sampler {
    child: Child,
    out: BufReader<ChildStdout>,
}

impl Sampler {
    pub fn new() -> Self {
        let script = format!(
            "$p=Get-Process -Id {}; while ([Console]::ReadLine() -ne $null) {{ \
             $p.Refresh(); [Console]::WriteLine([string]$p.WorkingSet64 + ' ' + \
             $p.TotalProcessorTime.Ticks + ' ' + [Environment]::ProcessorCount) }}",
            std::process::id()
        );
        let mut child = Command::new("powershell.exe")
            .creation_flags(0x0800_0000)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Self { child, out }
    }

    pub fn sample(&mut self) -> (i64, i64, i64) {
        writeln!(self.child.stdin.as_mut().unwrap(), "read").unwrap();
        let mut row = String::new();
        self.out.read_line(&mut row).unwrap();
        let mut fields = row.split_whitespace().map(|s| s.parse::<i64>().unwrap());
        (
            fields.next().unwrap(),
            fields.next().unwrap(),
            fields.next().unwrap(),
        )
    }
}
impl Drop for Sampler {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}
