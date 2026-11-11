//! The text report written by `lazy-rspec trace`.

use crate::state::{hex, set_hash};
use crate::tracer::{Ctx, ScopeReport, Sink, Stats, F_EXEC, F_LIST, F_PROBE, F_READ};
use std::io::{self, Write};

pub struct ReportSink<W: Write> {
    out: W,
}

impl<W: Write> ReportSink<W> {
    pub fn new(mut out: W) -> io::Result<Self> {
        writeln!(out, "lazy-rspec-trace\t1")?;
        Ok(ReportSink { out })
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.out.flush()
    }
}

impl<W: Write> Sink for ReportSink<W> {
    fn scope_closed(&mut self, _ctx: &mut Ctx, report: ScopeReport, _stats: &Stats) -> io::Result<()> {
        let out = &mut self.out;
        let pairs: Vec<_> = report.inputs.iter().map(|i| (i.path.clone(), i.state)).collect();
        out.write_all(b"S\t")?;
        out.write_all(&escape(&report.label))?;
        writeln!(out, "\t{}\t{}", hex(&set_hash(&pairs)), pairs.len())?;
        for i in &report.inputs {
            write!(out, "P\t{}\t{}\t{}\t", i.state.kind.name(), hex(&i.state.digest), flag_letters(i.flags))?;
            out.write_all(&escape(&i.path))?;
            out.write_all(b"\n")?;
        }
        for path in &report.outputs {
            out.write_all(b"O\t")?;
            out.write_all(&escape(path))?;
            out.write_all(b"\n")?;
        }
        Ok(())
    }
}

fn flag_letters(f: u8) -> String {
    let mut s = String::new();
    for (bit, c) in [(F_READ, 'r'), (F_LIST, 'l'), (F_PROBE, 'p'), (F_EXEC, 'x')] {
        if f & bit != 0 {
            s.push(c);
        }
    }
    s
}

/// Escape a path or label for the tab-separated report.
fn escape(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            _ => out.push(b),
        }
    }
    out
}
