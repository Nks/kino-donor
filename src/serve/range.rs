use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use crate::serve::ratelimit::{RateLimiter, Throughput};
use crate::shutdown::Stop;

pub struct RangeCtx<'a> {
    pub limiter: &'a RateLimiter,
    pub throughput: &'a Throughput,
    pub stop: &'a Stop,
    pub is_blocked: &'a dyn Fn() -> bool,
    pub on_bytes: &'a dyn Fn(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeOutcome {
    pub sent: u64,
    pub complete: bool,
    pub elapsed: Duration,
}

pub fn serve_file(
    file: &File,
    size: u64,
    range: (u64, u64),
    out: &mut impl Write,
    ctx: &RangeCtx<'_>,
) -> io::Result<RangeOutcome> {
    let (start, end) = range;
    if end < start {
        write_error(out, "invalid_range")?;
        return Ok(no_transfer());
    }
    if size == 0 {
        write_error(out, "empty_file")?;
        return Ok(no_transfer());
    }
    if start >= size {
        write_error(out, "range_out_of_bounds")?;
        return Ok(no_transfer());
    }
    let end = end.min(size - 1);
    let Some(length) = end
        .checked_sub(start)
        .and_then(|value| value.checked_add(1))
    else {
        write_error(out, "invalid_range")?;
        return Ok(no_transfer());
    };
    writeln!(
        out,
        "{{\"ok\": true, \"length\": {length}, \"total\": {size}}}"
    )?;

    let started = Instant::now();
    let chunk_size = ctx.limiter.chunk_size();
    if chunk_size == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty rate limit chunk",
        ));
    }
    let mut buffer = vec![0_u8; chunk_size];
    let mut sent = 0_u64;
    let mut remaining = length;
    let mut offset = start;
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
        let written = chunk
            .get(..read)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid positioned read"))?;
        out.write_all(written)?;
        (ctx.on_bytes)(count);
        sent += count;
        remaining -= count;
        offset += count;
    }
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

fn write_error(out: &mut impl Write, error: &str) -> io::Result<()> {
    writeln!(out, "{{\"ok\": false, \"error\": \"{error}\"}}")
}

fn no_transfer() -> RangeOutcome {
    RangeOutcome {
        sent: 0,
        complete: false,
        elapsed: Duration::ZERO,
    }
}
