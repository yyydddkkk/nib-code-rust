use super::MAX_BODY;
use anyhow::{Result, anyhow, bail, ensure};
use flate2::{Decompress, FlushDecompress, Status, read::MultiGzDecoder};
use http::{HeaderMap, header};
use std::io::{self, Read};

const CHUNK: usize = 16 * 1024;

pub(super) enum Encoding {
    Identity,
    Gzip,
    Deflate,
}

impl Encoding {
    pub(super) fn parse(headers: &HeaderMap) -> Result<Self> {
        let mut values = headers.get_all(header::CONTENT_ENCODING).iter();
        let Some(value) = values.next() else {
            return Ok(Self::Identity);
        };
        ensure!(values.next().is_none(), "unsupported content encoding");
        let value = value.as_bytes();
        if value.eq_ignore_ascii_case(b"identity") {
            Ok(Self::Identity)
        } else if value.eq_ignore_ascii_case(b"gzip") {
            Ok(Self::Gzip)
        } else if value.eq_ignore_ascii_case(b"deflate") {
            Ok(Self::Deflate)
        } else {
            bail!("unsupported content encoding")
        }
    }

    pub(super) fn decode(self, body: Vec<u8>, check: &impl Fn() -> Result<()>) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        let mut buf = [0; CHUNK];
        match self {
            Self::Identity => return Ok(body),
            Self::Gzip => {
                // Check input refills too: many empty members can consume a lot
                // of compressed input without producing a single output byte.
                let mut decoder = MultiGzDecoder::new(CheckedInput(&body, check));
                loop {
                    let result = decoder.read(&mut buf);
                    check()?;
                    let n = result.map_err(|_| anyhow!("invalid gzip response"))?;
                    if n == 0 {
                        break;
                    }
                    append(&mut output, &buf[..n])?;
                }
            }
            Self::Deflate => {
                // HTTP deflate is zlib-wrapped. Require StreamEnd, not just
                // input EOF, so a missing Adler-32 trailer cannot pass.
                let mut decoder = Decompress::new(true);
                loop {
                    check()?;
                    let pos = decoder.total_in() as usize;
                    let input = &body[pos..body.len().min(pos + CHUNK)];
                    let status = decoder
                        .decompress(input, &mut buf, FlushDecompress::None)
                        .map_err(|_| anyhow!("invalid deflate response"))?;
                    let n = decoder.total_out() as usize - output.len();
                    append(&mut output, &buf[..n])?;
                    let consumed = decoder.total_in() as usize;
                    if status == Status::StreamEnd {
                        ensure!(consumed == body.len(), "invalid deflate response");
                        break;
                    }
                    ensure!(consumed > pos || n > 0, "invalid deflate response");
                }
            }
        }
        Ok(output)
    }
}

struct CheckedInput<'a, F>(&'a [u8], &'a F);

impl<F: Fn() -> Result<()>> Read for CheckedInput<'_, F> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        (self.1)().map_err(io::Error::other)?;
        self.0.read(dst)
    }
}

pub(super) fn append(body: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    ensure!(data.len() <= MAX_BODY - body.len(), "response exceeds 5 MB");
    body.extend_from_slice(data);
    Ok(())
}
