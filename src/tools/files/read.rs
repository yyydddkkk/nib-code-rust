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
pub(super) fn page(
    reader: impl Read,
    options: ReadOptions,
    known_size: bool,
) -> Result<(Page, usize)> {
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
            if !known_size {
                bytes += std::io::copy(&mut reader, &mut std::io::sink())?;
                ensure!(bytes <= READ_LIMIT, "StreamTooLong");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_size_stream_is_checked_even_for_small_or_empty_page() {
        let over = std::io::repeat(b'x').take(READ_LIMIT + 1);
        let input = std::io::Cursor::new(b"first\n").chain(over);
        let error = page(
            input,
            ReadOptions {
                limit: Some(1),
                ..ReadOptions::default()
            },
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("StreamTooLong"));
        let input = std::io::repeat(b'x').take(READ_LIMIT + 1);
        assert!(
            page(
                input,
                ReadOptions {
                    limit: Some(0),
                    ..ReadOptions::default()
                },
                false
            )
            .is_err()
        );
    }

    #[test]
    fn known_size_page_stops_after_bounded_lookahead() {
        struct Counting<R> {
            inner: R,
            bytes: usize,
        }
        impl<R: Read> Read for Counting<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(buf)?;
                self.bytes += n;
                Ok(n)
            }
        }
        let mut data = vec![b'x'; READ_LIMIT as usize];
        data[..6].copy_from_slice(b"first\n");
        let mut reader = Counting {
            inner: std::io::Cursor::new(data),
            bytes: 0,
        };
        let (result, _) = page(
            &mut reader,
            ReadOptions {
                limit: Some(1),
                ..ReadOptions::default()
            },
            true,
        )
        .unwrap();
        assert_eq!(result.text, "first\n");
        assert_eq!(result.next_offset, Some(2));
        assert!(reader.bytes <= 16 * 1024);
    }

    #[test]
    fn streaming_pages_match_whole_file_slices_across_utf8_and_long_lines() {
        let mut bytes = vec![b'x'; 4 * 16384 + 7];
        bytes[16382..16390].copy_from_slice("中文\r\n".as_bytes());
        bytes[3 * 16384] = b'\n';
        bytes[3 * 16384 + 1] = b'\n';
        let text = std::str::from_utf8(&bytes).unwrap();
        let lines = text.split_inclusive('\n').collect::<Vec<_>>();
        for offset in [0, 1, 2, 3, 4, 5, 100, usize::MAX] {
            for limit in [0, 1, 2, 3, 2000, usize::MAX] {
                let start = (offset.max(1) - 1).min(lines.len());
                let end = start.saturating_add(limit).min(lines.len());
                for known in [true, false] {
                    let (result, _) = page(
                        bytes.as_slice(),
                        ReadOptions {
                            offset: Some(offset),
                            limit: Some(limit),
                            tail: None,
                        },
                        known,
                    )
                    .unwrap();
                    assert_eq!(result.text, lines[start..end].concat());
                    assert_eq!(result.next_offset, (end < lines.len()).then_some(end + 1));
                }
            }
        }
    }
}
