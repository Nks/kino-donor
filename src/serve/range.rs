use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use crate::serve::command::WireError;
use crate::serve::ratelimit::{RateLimiter, Throughput};
use crate::shutdown::Stop;

pub struct RangeCtx<'a> {
    pub limiter: &'a RateLimiter,
    pub throughput: &'a Throughput,
    pub stop: &'a Stop,
    pub is_blocked: &'a dyn Fn() -> bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangePlan {
    start: u64,
    length: u64,
    total: u64,
}

impl RangePlan {
    pub fn new((start, end): (u64, u64), size: u64) -> Result<Self, WireError> {
        if end < start {
            return Err(WireError::InvalidRange);
        }
        if size == 0 {
            return Err(WireError::EmptyFile);
        }
        if start >= size {
            return Err(WireError::RangeOutOfBounds);
        }
        Ok(Self {
            start,
            length: end.min(size - 1) - start + 1,
            total: size,
        })
    }

    pub fn header(&self) -> String {
        format!(
            "{{\"ok\": true, \"length\": {}, \"total\": {}}}\n",
            self.length, self.total
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeOutcome {
    pub sent: u64,
    pub complete: bool,
    pub elapsed: Duration,
}

pub fn serve_file(
    file: &File,
    plan: RangePlan,
    out: &mut impl Write,
    ctx: &RangeCtx<'_>,
) -> io::Result<RangeOutcome> {
    out.write_all(plan.header().as_bytes())?;

    let started = Instant::now();
    let chunk_size = ctx.limiter.chunk_size();
    let mut buffer = vec![0_u8; chunk_size];
    let mut sent = 0_u64;
    let mut remaining = plan.length;
    let mut offset = plan.start;
    while remaining > 0 {
        if ctx.stop.is_set() || (ctx.is_blocked)() {
            break;
        }
        let to_read = remaining.min(buffer.len() as u64) as usize;
        let (chunk, _) = buffer.split_at_mut(to_read);
        let read = loop {
            match file.read_at(&mut *chunk, offset) {
                Ok(read) => break read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        };
        if read == 0 {
            break;
        }
        let count = read as u64;
        let _ = ctx.limiter.consume(read, ctx.stop);
        if ctx.stop.is_set() || (ctx.is_blocked)() {
            break;
        }
        let written = chunk
            .get(..read)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid positioned read"))?;
        out.write_all(written)?;
        sent += count;
        remaining -= count;
        offset += count;
    }
    out.flush()?;
    let complete = remaining == 0;
    let ended = Instant::now();
    let elapsed = ended.saturating_duration_since(started);
    if sent > 0 && elapsed > Duration::ZERO {
        ctx.throughput.record(sent, started, ended);
    }
    Ok(RangeOutcome {
        sent,
        complete,
        elapsed,
    })
}
