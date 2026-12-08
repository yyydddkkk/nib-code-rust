use super::READ_LIMIT;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read},
};

#[derive(Debug, Default, Deserialize)]
pub struct ReadOptions {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    pub tail: Option<usize>,
}
#[derive(Debug, Serialize)]
pub struct Page {
    pub text: String,
    pub next_offset: Option<usize>,
}
pub(super) fn page(reader: impl Read, options: ReadOptions) -> Result<(Page, usize)> {
    let mut reader = BufReader::with_capacity(16 * 1024, reader.take(READ_LIMIT + 1));
    let offset = options.offset.unwrap_or(1).max(1);
    let limit = options.limit.unwrap_or(2000);
    if let Some(tail) = options.tail {
        ensure!(
            options.offset.is_none() && options.limit.is_none(),
            "tail cannot be combined with offset or limit"
        );
        ensure!(
            (1..=2000).contains(&tail),
            "tail must be between 1 and 2000"
        );
    }
    let mut line = Vec::new();
    let mut lines = VecDeque::new();
    let mut output = Vec::new();
    let mut number = 1usize;
    let mut bytes = 0u64;
    let mut next = None;
    loop {
        if options.tail.is_none() && number >= offset && number - offset >= limit {
            if !reader.fill_buf()?.is_empty() {
                next = Some(number);
            }
            break;
        }
        line.clear();
        let n = if options.tail.is_none() && number < offset {
            reader.skip_until(b'\n')?
        } else {
            reader.read_until(b'\n', &mut line)?
        };
        if n == 0 {
            break;
        }
        bytes += n as u64;
        ensure!(bytes <= READ_LIMIT, "StreamTooLong");
        if let Some(tail) = options.tail {
            if lines.len() == tail {
                lines.pop_front();
            }
            lines.push_back(line.clone());
        } else if number >= offset {
            output.extend_from_slice(&line);
        }
        number += 1;
    }
    let first = if options.tail.is_some() {
        let first = number - lines.len();
        for line in lines {
            output.extend(line);
        }
        first
    } else {
        offset
    };
    Ok((
        Page {
            text: String::from_utf8_lossy(&output).into_owned(),
            next_offset: next,
        },
        first,
    ))
}
