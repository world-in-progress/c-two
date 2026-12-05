//! The private content coding used between iroh mesh peers.

use std::{io, sync::OnceLock, time::Duration};

use axum::body::{Body, BodyDataStream, Bytes};
use bytes::Buf;
use c2_mem::{DomainBudget, MemoryReservation, ReusableWindow};
use futures::StreamExt;
use http::{HeaderMap, header};
use zstd::stream::raw::{self, CParameter, DParameter, Operation};

pub(super) const ZSTD_ENCODING: &str = "zstd";
pub(super) const DECODED_LENGTH_HEADER: &str = "x-c2-decoded-length";
pub(super) const MIN_COMPRESS_BYTES: u64 = 4096;
const ZSTD_LEVEL: i32 = 1;
const ZSTD_ENCODE_WINDOW_LOG: u32 = 20;
const ZSTD_DECODE_WINDOW_LOG_MAX: u32 = 23;

const OUTPUT_BYTES: u64 = 64 * 1024;
const WORKSPACE_MARGIN: u64 = 512 * 1024;
const ENCODE_WORKSPACE_FLOOR: u64 = 2 * 1024 * 1024;
const DECODE_WORKSPACE_FLOOR: u64 = 9 * 1024 * 1024;

/// Use zstd's streaming estimators for the exact configured windows. The
/// estimators include the history and internal streaming buffers; round up and
/// add a small margin before reserving them from the role domain.
fn workspace_sizes() -> Option<(u64, u64)> {
    static SIZES: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    *SIZES.get_or_init(|| {
        use zstd::zstd_safe::zstd_sys;
        // SAFETY: these stateless zstd functions accept the returned parameter
        // struct by value and have no pointers or side effects.
        let (encoder, decoder) = unsafe {
            let mut params = zstd_sys::ZSTD_getCParams(ZSTD_LEVEL, u64::MAX, 0);
            params.windowLog = ZSTD_ENCODE_WINDOW_LOG;
            let encoder = zstd_sys::ZSTD_estimateCStreamSize_usingCParams(params);
            let decoder = zstd_sys::ZSTD_estimateDStreamSize(1usize << ZSTD_DECODE_WINDOW_LOG_MAX);
            if zstd_sys::ZSTD_isError(encoder) != 0 || zstd_sys::ZSTD_isError(decoder) != 0 {
                return None;
            }
            (encoder, decoder)
        };
        fn padded(size: usize, floor: u64) -> Option<u64> {
            let size = u64::try_from(size).ok()?.checked_add(WORKSPACE_MARGIN)?;
            Some(size.checked_add(OUTPUT_BYTES - 1)? / OUTPUT_BYTES * OUTPUT_BYTES)
                .map(|n| n.max(floor))
        }
        Some((
            padded(encoder, ENCODE_WORKSPACE_FLOOR)?,
            padded(decoder, DECODE_WORKSPACE_FLOOR)?,
        ))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContentCoding {
    Identity,
    Zstd,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Flow {
    Upload,
    Unary,
    Stream,
    #[cfg(test)]
    Topic,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct WireObservation {
    pub(super) streams: u64,
    pub(super) plain_bytes: u64,
    pub(super) wire_bytes: u64,
}

#[cfg(test)]
fn observations()
-> &'static std::sync::Mutex<std::collections::HashMap<(u64, Flow), WireObservation>> {
    static VALUES: OnceLock<
        std::sync::Mutex<std::collections::HashMap<(u64, Flow), WireObservation>>,
    > = OnceLock::new();
    VALUES.get_or_init(Default::default)
}

#[cfg(test)]
pub(super) fn observe(domain: u64, flow: Flow, starts: u64, plain: u64, wire: u64) {
    let mut values = observations().lock().unwrap();
    let value = values.entry((domain, flow)).or_default();
    value.streams += starts;
    value.plain_bytes += plain;
    value.wire_bytes += wire;
}

#[cfg(test)]
pub(super) fn observation(domain: u64, flow: Flow) -> WireObservation {
    observations()
        .lock()
        .unwrap()
        .get(&(domain, flow))
        .copied()
        .unwrap_or_default()
}

fn trim_ows(value: &str) -> &str {
    value.trim_matches([' ', '\t'])
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn quality(value: &str) -> Option<bool> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    match whole {
        "0" => Some(fraction.bytes().any(|c| c != b'0')),
        "1" if fraction.bytes().all(|c| c == b'0') => Some(true),
        _ => None,
    }
}

/// Require an explicit, valid zstd entry; a wildcard does not negotiate it.
pub(super) fn accepts_zstd(headers: &HeaderMap) -> bool {
    let mut accepted = false;
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(value) = value.to_str() else {
            return false;
        };
        for item in value.split(',') {
            let item = trim_ows(item);
            if item.is_empty() {
                continue;
            }
            let mut parts = item.split(';');
            let coding = trim_ows(parts.next().unwrap_or_default());
            if !token(coding) {
                return false;
            }
            let q = if let Some(parameter) = parts.next() {
                let parameter = trim_ows(parameter);
                let Some((name, value)) = parameter.split_once('=') else {
                    return false;
                };
                if !name.eq_ignore_ascii_case("q") || parts.next().is_some() {
                    return false;
                }
                let Some(q) = quality(value) else {
                    return false;
                };
                q
            } else {
                true
            };
            if coding.eq_ignore_ascii_case(ZSTD_ENCODING) {
                if !q {
                    return false;
                }
                accepted = true;
            }
        }
    }
    accepted
}

pub(super) fn parse_content_encoding(headers: &HeaderMap) -> Result<ContentCoding, &'static str> {
    let mut values = headers.get_all(header::CONTENT_ENCODING).iter();
    let Some(value) = values.next() else {
        return Ok(ContentCoding::Identity);
    };
    if values.next().is_some() {
        return Err("multiple Content-Encoding headers");
    }
    let value = trim_ows(value.to_str().map_err(|_| "invalid Content-Encoding")?);
    if value.eq_ignore_ascii_case("identity") {
        Ok(ContentCoding::Identity)
    } else if value.eq_ignore_ascii_case(ZSTD_ENCODING) {
        Ok(ContentCoding::Zstd)
    } else {
        Err("unsupported Content-Encoding")
    }
}

pub(super) fn parse_decoded_length(headers: &HeaderMap) -> Result<Option<u64>, &'static str> {
    let mut values = headers.get_all(DECODED_LENGTH_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err("multiple decoded length headers");
    }
    let value = value.to_str().map_err(|_| "invalid decoded length")?;
    if value.is_empty() || !value.bytes().all(|c| c.is_ascii_digit()) {
        return Err("invalid decoded length");
    }
    value
        .parse()
        .map(Some)
        .map_err(|_| "invalid decoded length")
}

fn encoder_reservation_bytes() -> Option<u64> {
    workspace_sizes()?.0.checked_add(OUTPUT_BYTES)
}

fn decoder_reservation_bytes() -> Option<u64> {
    workspace_sizes()?.1.checked_add(OUTPUT_BYTES)
}

pub(super) fn reserve_encoder(budget: &DomainBudget) -> Option<MemoryReservation> {
    budget.try_reserve_memory(encoder_reservation_bytes()?).ok()
}

pub(super) fn reserve_decoder(budget: &DomainBudget) -> Option<MemoryReservation> {
    budget.try_reserve_memory(decoder_reservation_bytes()?).ok()
}

pub(super) struct BudgetedZstdEncoder {
    raw: raw::Encoder<'static>,
    _workspace: MemoryReservation,
}

impl BudgetedZstdEncoder {
    pub(super) fn new(workspace: MemoryReservation) -> io::Result<Self> {
        if workspace_sizes().is_none_or(|sizes| workspace.bytes() < sizes.0) {
            return Err(io::Error::other("insufficient zstd encoder workspace"));
        }
        let mut raw = raw::Encoder::new(ZSTD_LEVEL)?;
        raw.set_parameter(CParameter::WindowLog(ZSTD_ENCODE_WINDOW_LOG))?;
        raw.set_parameter(CParameter::ChecksumFlag(true))?;
        Ok(Self {
            raw,
            _workspace: workspace,
        })
    }

    pub(super) fn run(&mut self, input: &[u8], output: &mut [u8]) -> io::Result<raw::Status> {
        self.raw.run_on_buffers(input, output)
    }

    pub(super) fn flush(&mut self, output: &mut [u8]) -> io::Result<(usize, usize)> {
        let mut output = raw::OutBuffer::around(output);
        let remaining = self.raw.flush(&mut output)?;
        Ok((output.pos(), remaining))
    }

    pub(super) fn finish(&mut self, output: &mut [u8]) -> io::Result<(usize, usize)> {
        let mut output = raw::OutBuffer::around(output);
        let remaining = self.raw.finish(&mut output, true)?;
        Ok((output.pos(), remaining))
    }
}

pub(super) struct BudgetedZstdDecoder {
    raw: raw::Decoder<'static>,
    _workspace: MemoryReservation,
    finished: bool,
}

impl BudgetedZstdDecoder {
    pub(super) fn new(workspace: MemoryReservation) -> io::Result<Self> {
        if workspace_sizes().is_none_or(|sizes| workspace.bytes() < sizes.1) {
            return Err(io::Error::other("insufficient zstd decoder workspace"));
        }
        let mut raw = raw::Decoder::new()?;
        raw.set_parameter(DParameter::WindowLogMax(ZSTD_DECODE_WINDOW_LOG_MAX))?;
        Ok(Self {
            raw,
            _workspace: workspace,
            finished: false,
        })
    }

    pub(super) fn run(&mut self, input: &[u8], output: &mut [u8]) -> io::Result<raw::Status> {
        if self.finished {
            return Err(io::Error::other("bytes after zstd frame"));
        }
        let status = self.raw.run_on_buffers(input, output)?;
        self.finished = status.remaining == 0;
        Ok(status)
    }

    pub(super) fn is_finished(&self) -> bool {
        self.finished
    }
}

/// Decode one frame in bounded, pull-driven slices. For a declared length the
/// final plaintext slice is withheld until the frame and transport both end.
pub(super) fn decode_body(
    body: Body,
    mut reservation: MemoryReservation,
    expected: Option<u64>,
    idle_timeout: Option<Duration>,
) -> io::Result<Body> {
    let output = reservation
        .split_off(OUTPUT_BYTES)
        .map_err(io::Error::other)?;
    let state = DecodedBody {
        source: body.into_data_stream(),
        input: Bytes::new(),
        decoder: BudgetedZstdDecoder::new(reservation)?,
        window: output.into_reusable_window(),
        expected,
        idle_timeout,
        decoded: 0,
        ended: false,
    };
    Ok(Body::from_stream(futures::stream::try_unfold(
        state,
        |mut state| async move {
            match state.next().await? {
                Some(bytes) => Ok::<_, io::Error>(Some((bytes, state))),
                None => Ok(None),
            }
        },
    )))
}

struct DecodedBody {
    source: BodyDataStream,
    input: Bytes,
    decoder: BudgetedZstdDecoder,
    window: ReusableWindow,
    expected: Option<u64>,
    idle_timeout: Option<Duration>,
    decoded: u64,
    ended: bool,
}

impl DecodedBody {
    async fn input(&mut self) -> io::Result<bool> {
        if !self.input.is_empty() {
            return Ok(true);
        }
        self.input = Bytes::new();
        match super::router::next_body_chunk(&mut self.source, self.idle_timeout).await? {
            Some(bytes) => {
                self.input = bytes;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Called after exactly the declared output is produced. A one-byte probe
    /// detects excess plaintext without allocating a second window or waiting
    /// for the final slice, which is deliberately still held by this task.
    async fn finish_declared(&mut self) -> io::Result<()> {
        while !self.decoder.is_finished() {
            let mut probe = [0u8; 1];
            let status = self.decoder.run(&self.input, &mut probe)?;
            self.input.advance(status.bytes_read);
            if status.bytes_written != 0 {
                return Err(io::Error::other(
                    "zstd output exceeds declared decoded length",
                ));
            }
            if status.bytes_read == 0 && !self.decoder.is_finished() {
                if !self.input.is_empty() {
                    return Err(io::Error::other("zstd decoder made no progress"));
                }
                if !self.input().await? {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated zstd frame",
                    ));
                }
            }
        }
        self.finish_eof().await
    }

    async fn finish_eof(&mut self) -> io::Result<()> {
        if self
            .expected
            .is_some_and(|expected| expected != self.decoded)
        {
            return Err(io::Error::other("zstd decoded length mismatch"));
        }
        if self.input().await? {
            return Err(io::Error::other("bytes after zstd frame"));
        }
        self.ended = true;
        Ok(())
    }

    async fn next(&mut self) -> io::Result<Option<Bytes>> {
        if self.ended {
            return Ok(None);
        }
        if self.expected == Some(self.decoded) {
            self.finish_declared().await?;
            return Ok(None);
        }
        loop {
            if self.decoder.is_finished() {
                self.finish_eof().await?;
                return Ok(None);
            }
            let width = self.expected.map_or(OUTPUT_BYTES, |expected| {
                (expected - self.decoded).min(OUTPUT_BYTES)
            });
            let slice = self.window.reserve(width).await.map_err(io::Error::other)?;
            let mut output = Vec::new();
            output
                .try_reserve_exact(width as usize)
                .map_err(io::Error::other)?;
            if output.capacity() as u64 > slice.bytes() {
                return Err(io::Error::other(
                    "zstd output allocation exceeds its window",
                ));
            }
            output.resize(width as usize, 0);
            let status = self.decoder.run(&self.input, &mut output)?;
            self.input.advance(status.bytes_read);
            output.truncate(status.bytes_written);
            self.decoded = self
                .decoded
                .checked_add(status.bytes_written as u64)
                .ok_or_else(|| io::Error::other("zstd decoded length overflow"))?;
            if status.bytes_written != 0 {
                let bytes = Bytes::from_owner(slice.into_buffer(output));
                if self.expected == Some(self.decoded) {
                    self.finish_declared().await?;
                } else if self.decoder.is_finished() {
                    self.finish_eof().await?;
                }
                return Ok(Some(bytes));
            }
            if status.bytes_read == 0 && !self.decoder.is_finished() {
                drop(slice);
                if !self.input.is_empty() {
                    return Err(io::Error::other("zstd decoder made no progress"));
                }
                if !self.input().await? {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated zstd frame",
                    ));
                }
            }
        }
    }
}

/// Encode a finite body without collecting its input or starting a reader task.
pub(super) fn encode_body(
    body: Body,
    mut reservation: MemoryReservation,
    flow: Flow,
) -> io::Result<Body> {
    encode_body_with_mode(body, &mut reservation, false, flow)
}

pub(super) fn encode_stream_body(
    body: Body,
    mut reservation: MemoryReservation,
) -> io::Result<Body> {
    encode_body_with_mode(body, &mut reservation, true, Flow::Stream)
}

fn encode_body_with_mode(
    body: Body,
    reservation: &mut MemoryReservation,
    records: bool,
    _flow: Flow,
) -> io::Result<Body> {
    #[cfg(test)]
    let domain_id = reservation.domain_budget().domain_id();
    let (encoder, window) = encoder_parts(reservation)?;
    #[cfg(test)]
    observe(domain_id, _flow, 1, 0, 0);
    let state = EncodedBody {
        source: body.into_data_stream(),
        input: Bytes::new(),
        encoder,
        window,
        input_ended: false,
        ended: false,
        records,
        item_remaining: 0,
        expect_data: None,
        flush_after_input: false,
        finish_after_input: false,
        flush_pending: false,
        #[cfg(test)]
        observation: (domain_id, _flow),
    };
    Ok(Body::from_stream(futures::stream::try_unfold(
        state,
        |mut state| async move {
            match state.next().await? {
                Some(bytes) => Ok::<_, io::Error>(Some((bytes, state))),
                None => Ok(None),
            }
        },
    )))
}

pub(super) fn encoder_parts(
    reservation: &mut MemoryReservation,
) -> io::Result<(BudgetedZstdEncoder, ReusableWindow)> {
    let output = reservation
        .split_off(OUTPUT_BYTES)
        .map_err(io::Error::other)?;
    let bytes = workspace_sizes()
        .ok_or_else(|| io::Error::other("zstd workspace estimation failed"))?
        .0;
    let workspace = reservation.split_off(bytes).map_err(io::Error::other)?;
    Ok((
        BudgetedZstdEncoder::new(workspace)?,
        output.into_reusable_window(),
    ))
}

struct EncodedBody {
    source: BodyDataStream,
    input: Bytes,
    encoder: BudgetedZstdEncoder,
    window: ReusableWindow,
    input_ended: bool,
    ended: bool,
    records: bool,
    item_remaining: u64,
    expect_data: Option<u64>,
    flush_after_input: bool,
    finish_after_input: bool,
    flush_pending: bool,
    #[cfg(test)]
    observation: (u64, Flow),
}

impl EncodedBody {
    fn record_input(&mut self) -> io::Result<()> {
        use c2_http::stream_wire::{self, HttpStreamRecordKind};
        if !self.records {
            return Ok(());
        }
        if let Some(length) = self.expect_data.take() {
            if self.input.len() as u64 != length || length > self.item_remaining {
                return Err(io::Error::other("invalid stream payload frame"));
            }
            self.item_remaining -= length;
            self.flush_after_input = self.item_remaining == 0;
            return Ok(());
        }
        if self.input.len() < stream_wire::RECORD_HEADER_LEN {
            return Err(io::Error::other("invalid stream record frame"));
        }
        let header: [u8; stream_wire::RECORD_HEADER_LEN] = self.input
            [..stream_wire::RECORD_HEADER_LEN]
            .try_into()
            .unwrap();
        let (kind, length) = stream_wire::decode_header(header).map_err(io::Error::other)?;
        match kind {
            HttpStreamRecordKind::ItemBegin => {
                if self.input.len() != stream_wire::RECORD_HEADER_LEN + 8 {
                    return Err(io::Error::other("invalid stream item begin"));
                }
                self.item_remaining = stream_wire::decode_item_begin(
                    self.input[stream_wire::RECORD_HEADER_LEN..]
                        .try_into()
                        .unwrap(),
                );
                self.flush_after_input = self.item_remaining == 0;
            }
            HttpStreamRecordKind::ItemData => {
                if self.input.len() != stream_wire::RECORD_HEADER_LEN {
                    return Err(io::Error::other("invalid stream item data header"));
                }
                self.expect_data = Some(length);
            }
            HttpStreamRecordKind::CallEnd | HttpStreamRecordKind::Failure => {
                self.finish_after_input = true;
            }
        }
        Ok(())
    }

    async fn next(&mut self) -> io::Result<Option<Bytes>> {
        if self.ended {
            return Ok(None);
        }
        loop {
            while self.input.is_empty() && !self.input_ended && !self.flush_pending {
                self.input = Bytes::new();
                match self.source.next().await {
                    Some(Ok(bytes)) => {
                        self.input = bytes;
                        if !self.input.is_empty() {
                            self.record_input()?;
                        }
                    }
                    Some(Err(error)) => return Err(io::Error::other(error)),
                    None => self.input_ended = true,
                }
            }
            let slice = self
                .window
                .reserve(OUTPUT_BYTES)
                .await
                .map_err(io::Error::other)?;
            let mut output = Vec::new();
            output
                .try_reserve_exact(OUTPUT_BYTES as usize)
                .map_err(io::Error::other)?;
            if output.capacity() as u64 > slice.bytes() {
                return Err(io::Error::other(
                    "zstd output allocation exceeds its window",
                ));
            }
            output.resize(OUTPUT_BYTES as usize, 0);
            let written = if self.flush_pending {
                let (written, remaining) = self.encoder.flush(&mut output)?;
                self.flush_pending = remaining != 0;
                written
            } else if self.input_ended {
                let (written, remaining) = self.encoder.finish(&mut output)?;
                self.ended = remaining == 0;
                written
            } else {
                let status = self.encoder.run(&self.input, &mut output)?;
                #[cfg(test)]
                observe(
                    self.observation.0,
                    self.observation.1,
                    0,
                    status.bytes_read as u64,
                    0,
                );
                if self.records && status.bytes_written == output.len() {
                    self.flush_pending = true;
                }
                self.input.advance(status.bytes_read);
                if self.input.is_empty() {
                    self.input = Bytes::new();
                    self.flush_pending |= std::mem::take(&mut self.flush_after_input);
                    if std::mem::take(&mut self.finish_after_input) {
                        self.input_ended = true;
                    }
                }
                if status.bytes_read == 0 && status.bytes_written == 0 {
                    return Err(io::Error::other("zstd encoder made no progress"));
                }
                status.bytes_written
            };
            if written != 0 {
                #[cfg(test)]
                observe(self.observation.0, self.observation.1, 0, 0, written as u64);
                output.truncate(written);
                return Ok(Some(Bytes::from_owner(slice.into_buffer(output))));
            }
            if self.ended {
                return Ok(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn budget(bytes: u64) -> DomainBudget {
        DomainBudget::from_limits(&c2_config::DomainLimits {
            memory_budget_bytes: bytes,
            ..Default::default()
        })
    }

    #[test]
    fn estimated_workspaces_fit_together_in_a_32_mib_domain() {
        let (encoder, decoder) = workspace_sizes().expect("zstd estimates");
        assert!(
            encoder >= ENCODE_WORKSPACE_FLOOR && encoder < 4 * 1024 * 1024,
            "encoder={encoder}"
        );
        assert!(
            decoder >= DECODE_WORKSPACE_FLOOR && decoder < 12 * 1024 * 1024,
            "decoder={decoder}"
        );
        let budget = budget(32 * 1024 * 1024);
        let encode = reserve_encoder(&budget).unwrap();
        let decode = reserve_decoder(&budget).unwrap();
        assert!(budget.snapshot().memory.used_bytes < 16 * 1024 * 1024);
        drop((encode, decode));
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }

    async fn read_body(body: Body) -> Result<Vec<u8>, axum::Error> {
        let mut stream = body.into_data_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            bytes.extend_from_slice(&chunk?);
        }
        Ok(bytes)
    }

    #[test]
    fn accept_encoding_requires_valid_explicit_positive_zstd() {
        for (value, expected) in [
            ("zstd", true),
            ("gzip, ZSTD;q=0.001", true),
            ("zstd;q=1.000", true),
            ("zstd;q=0", false),
            ("zstd;q=0.000", false),
            ("*", false),
            ("zstd;q=1.001", false),
            ("zstd;q=0.0001", false),
            ("zstd;q=bogus", false),
            ("zstd;q=0.5;other=1", false),
            ("zstd, zstd;q=0", false),
            ("zstd, ???", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::ACCEPT_ENCODING,
                HeaderValue::from_str(value).unwrap(),
            );
            assert_eq!(accepts_zstd(&headers), expected, "{value}");
        }
    }

    #[test]
    fn content_coding_and_decoded_length_reject_ambiguity() {
        let mut headers = HeaderMap::new();
        assert_eq!(
            parse_content_encoding(&headers),
            Ok(ContentCoding::Identity)
        );
        assert_eq!(parse_decoded_length(&headers), Ok(None));
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("Zstd"));
        assert_eq!(parse_content_encoding(&headers), Ok(ContentCoding::Zstd));
        headers.append(header::CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        assert!(parse_content_encoding(&headers).is_err());
        headers.insert(
            header::CONTENT_ENCODING,
            HeaderValue::from_static("zstd, identity"),
        );
        assert!(parse_content_encoding(&headers).is_err());
        headers.insert(
            DECODED_LENGTH_HEADER,
            HeaderValue::from_static("18446744073709551615"),
        );
        assert_eq!(parse_decoded_length(&headers), Ok(Some(u64::MAX)));
        headers.insert(
            DECODED_LENGTH_HEADER,
            HeaderValue::from_static("18446744073709551616"),
        );
        assert!(parse_decoded_length(&headers).is_err());
        headers.insert(DECODED_LENGTH_HEADER, HeaderValue::from_static("+1"));
        assert!(parse_decoded_length(&headers).is_err());
        headers.append(DECODED_LENGTH_HEADER, HeaderValue::from_static("1"));
        assert!(parse_decoded_length(&headers).is_err());
    }

    #[tokio::test]
    async fn decoder_streams_and_releases_its_reservation() {
        let source = vec![42; 256 * 1024];
        let encoded = zstd::stream::encode_all(source.as_slice(), 1).unwrap();
        let pieces: Vec<_> = encoded
            .chunks(3)
            .map(|chunk| Ok::<_, io::Error>(Bytes::copy_from_slice(chunk)))
            .collect();
        let budget = budget(64 * 1024 * 1024);
        let guard = reserve_decoder(&budget).unwrap();
        let body = decode_body(
            Body::from_stream(futures::stream::iter(pieces)),
            guard,
            Some(source.len() as u64),
            None,
        )
        .unwrap();
        let decoded = read_body(body).await.unwrap();
        assert_eq!(decoded, source);
        drop(decoded);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn encoder_streams_without_retaining_its_budget() {
        let source = vec![42; 256 * 1024];
        let pieces: Vec<_> = source
            .chunks(997)
            .map(|chunk| Ok::<_, io::Error>(Bytes::copy_from_slice(chunk)))
            .collect();
        let budget = budget(64 * 1024 * 1024);
        let body = encode_body(
            Body::from_stream(futures::stream::iter(pieces)),
            reserve_encoder(&budget).unwrap(),
            Flow::Upload,
        )
        .unwrap();
        let encoded = read_body(body).await.unwrap();
        assert!(encoded.len() < source.len() / 10);
        let decoded = zstd::stream::decode_all(encoded.as_slice()).unwrap();
        assert_eq!(decoded, source);
        drop(encoded);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn decoder_withholds_final_plaintext_until_frame_and_eof_are_valid() {
        for source in [Vec::new(), vec![7; 4096]] {
            use std::io::Write;
            let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
            encoder.include_checksum(true).unwrap();
            encoder.write_all(&source).unwrap();
            let encoded = encoder.finish().unwrap();
            let mut raw = raw::Decoder::new().unwrap();
            let mut output = vec![0; source.len().max(1)];
            let truncated = raw
                .run_on_buffers(&encoded[..encoded.len() - 1], &mut output)
                .unwrap();
            assert_eq!(truncated.bytes_written, source.len());
            assert_ne!(truncated.remaining, 0);
            for bad in [
                encoded[..encoded.len() - 1].to_vec(),
                [encoded.clone(), vec![0]].concat(),
            ] {
                let budget = budget(64 * 1024 * 1024);
                let body = decode_body(
                    Body::from(bad),
                    reserve_decoder(&budget).unwrap(),
                    Some(source.len() as u64),
                    None,
                )
                .unwrap();
                let mut stream = body.into_data_stream();
                assert!(
                    matches!(stream.next().await, Some(Err(_))),
                    "final plaintext was released"
                );
                drop(stream);
                assert_eq!(budget.snapshot().memory.used_bytes, 0);
            }
        }
    }

    #[tokio::test]
    async fn decoder_rejects_extra_output_and_mismatched_length() {
        let source = vec![7; 4096];
        let encoded = zstd::stream::encode_all(source.as_slice(), 1).unwrap();
        for length in [0, 1, 4095, 4097] {
            let budget = budget(64 * 1024 * 1024);
            let body = decode_body(
                Body::from(encoded.clone()),
                reserve_decoder(&budget).unwrap(),
                Some(length),
                None,
            )
            .unwrap();
            assert!(read_body(body).await.is_err());
            assert_eq!(budget.snapshot().memory.used_bytes, 0);
        }
        let small = budget(128 * 1024);
        assert!(reserve_encoder(&small).is_none());
        assert!(reserve_decoder(&small).is_none());
        assert_eq!(small.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn zero_length_stream_item_is_flushed_before_a_long_silence() {
        let budget = budget(64 * 1024 * 1024);
        let (sender, receiver) = futures::channel::mpsc::unbounded::<Result<Bytes, io::Error>>();
        let encoded = encode_stream_body(
            Body::from_stream(receiver),
            reserve_encoder(&budget).unwrap(),
        )
        .unwrap();
        let decoded = decode_body(encoded, reserve_decoder(&budget).unwrap(), None, None).unwrap();
        let mut stream = decoded.into_data_stream();
        let record = c2_http::stream_wire::encode_item_begin(0);
        sender
            .unbounded_send(Ok(Bytes::copy_from_slice(&record)))
            .unwrap();
        let received = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("zero item was not flushed")
            .unwrap()
            .unwrap();
        assert_eq!(received.as_ref(), record);
        drop(received);
        drop(stream);
        drop(sender);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn small_stream_item_is_flushed_before_a_long_silence() {
        let budget = budget(32 * 1024 * 1024);
        let (sender, receiver) = futures::channel::mpsc::unbounded::<Result<Bytes, io::Error>>();
        let encoded = encode_stream_body(
            Body::from_stream(receiver),
            reserve_encoder(&budget).unwrap(),
        )
        .unwrap();
        let decoded = decode_body(encoded, reserve_decoder(&budget).unwrap(), None, None).unwrap();
        let mut stream = decoded.into_data_stream();
        let begin = c2_http::stream_wire::encode_item_begin(3);
        let header = c2_http::stream_wire::encode_header(
            c2_http::stream_wire::HttpStreamRecordKind::ItemData,
            3,
        );
        let expected = [begin.as_slice(), header.as_slice(), b"one"].concat();
        sender
            .unbounded_send(Ok(Bytes::copy_from_slice(&begin)))
            .unwrap();
        sender
            .unbounded_send(Ok(Bytes::copy_from_slice(&header)))
            .unwrap();
        sender
            .unbounded_send(Ok(Bytes::from_static(b"one")))
            .unwrap();
        let received = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut bytes = Vec::new();
            while bytes.len() < expected.len() {
                bytes.extend_from_slice(&stream.next().await.unwrap().unwrap());
            }
            bytes
        })
        .await
        .expect("small item was not flushed");
        assert_eq!(received, expected);
        drop(stream);
        drop(sender);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }

    #[tokio::test]
    async fn decoder_idle_timeout_tracks_compressed_input_progress() {
        let source = vec![9u8; 8 * 1024];
        let encoded = zstd::stream::encode_all(source.as_slice(), 1).unwrap();
        let budget = budget(64 * 1024 * 1024);

        // Steady raw chunks spaced below idle_timeout succeed even when total
        // assembly duration exceeds idle_timeout.
        let (sender, receiver) = futures::channel::mpsc::unbounded::<Result<Bytes, io::Error>>();
        let encoded_copy = encoded.clone();
        let feeder = tokio::spawn(async move {
            let step = (encoded_copy.len() / 5).max(1);
            for chunk in encoded_copy.chunks(step) {
                tokio::time::sleep(Duration::from_millis(35)).await;
                sender
                    .unbounded_send(Ok(Bytes::copy_from_slice(chunk)))
                    .unwrap();
            }
        });
        let body = decode_body(
            Body::from_stream(receiver),
            reserve_decoder(&budget).unwrap(),
            Some(source.len() as u64),
            Some(Duration::from_millis(120)),
        )
        .unwrap();
        let decoded = read_body(body).await.unwrap();
        feeder.await.unwrap();
        assert_eq!(decoded, source);
        drop(decoded);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);

        // Stalling after partial compressed input surfaces TimedOut cleanly.
        let (_stall_sender, stall_receiver) =
            futures::channel::mpsc::unbounded::<Result<Bytes, io::Error>>();
        _stall_sender
            .unbounded_send(Ok(Bytes::copy_from_slice(&encoded[..encoded.len() / 2])))
            .unwrap();
        let body = decode_body(
            Body::from_stream(stall_receiver),
            reserve_decoder(&budget).unwrap(),
            Some(source.len() as u64),
            Some(Duration::from_millis(80)),
        )
        .unwrap();
        let mut stream = body.into_data_stream();
        let err = super::super::router::next_body_chunk(&mut stream, None)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        drop(stream);
        assert_eq!(budget.snapshot().memory.used_bytes, 0);
    }
}
