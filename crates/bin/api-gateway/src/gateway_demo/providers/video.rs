use anyhow::ensure;
use reqwest::header::HeaderMap;
use std::{collections::HashMap, ops::Range};

use super::super::{
    artifacts::FetchedVideo,
    capabilities::{OperationKind, OutputFormat},
    catalog::{Adapter, Offer, Pricing},
};
use super::connector::MediaInput;

pub(in crate::gateway_demo) const MAX_PROMPT_BYTES: usize = 2048;
pub(super) const WAN_SEED_MODEL: &str = "wan/v2.6/text-to-video";
pub(super) const SEED_HEADER: &str = "x-tokencraft-video-seed";
const DURATION_TOLERANCE_MS: u32 = 150;

pub(in crate::gateway_demo) fn declares_seed(offer: &Offer) -> bool {
    offer.capabilities.iter().any(|capability| capability.output.seed)
}

pub(in crate::gateway_demo) fn validate_seed_capability(offer: &Offer) -> anyhow::Result<()> {
    if !declares_seed(offer) {
        return Ok(());
    }
    ensure!(offer.adapter == Adapter::ConnectorQueue && offer.provider.as_str() == "fal"
        && offer.upstream_model.as_deref() == Some(WAN_SEED_MODEL) && offer.capabilities.len() == 1
        && matches!(&offer.pricing, Pricing::Video { durations_seconds, aspect_ratios, resolution, .. }
            if matches!(resolution.as_str(), "720p" | "1080p")
                && durations_seconds.iter().all(|duration| matches!(duration, 5 | 10 | 15))
                && aspect_ratios.iter().all(|ratio| matches!(ratio.as_str(), "16:9" | "9:16" | "1:1" | "4:3" | "3:4")))
        && offer.capability(OperationKind::TextToVideo).is_some_and(|capability| {
            let output = &capability.output;
            capability.inputs.is_empty() && capability.features.is_empty() && output.formats == [OutputFormat::Mp4]
                && output.styles.is_empty() && output.qualities.is_empty()
        }), "offer {} requires the reviewed Fal Wan 2.6 text-to-video connector for video seed", offer.id);
    Ok(())
}

pub(super) fn accepts_seed(input: &MediaInput, offer: &Offer) -> bool {
    let MediaInput::Video { duration_seconds, aspect_ratio, resolution, first_frame: None, assets, output, .. } = input else {
        return false;
    };
    assets.is_empty() && matches!(&offer.pricing, Pricing::Video {
        durations_seconds, aspect_ratios, resolution: tier, ..
    } if durations_seconds.contains(duration_seconds) && aspect_ratios.contains(aspect_ratio) && tier == resolution)
        && offer.capability(OperationKind::TextToVideo).is_some_and(|capability| capability.output.supports(output))
}

pub(super) fn reported_seed(headers: &HeaderMap) -> Option<u32> {
    let mut values = headers.get_all(SEED_HEADER).iter();
    let raw = values.next()?.to_str().ok()?;
    if values.next().is_some() || raw.is_empty() || raw.len() > 10 || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

pub(super) fn parse(
    bytes: Vec<u8>,
    expected_seconds: u16,
    expected_size: (u32, u32),
) -> Option<FetchedVideo> {
    let mut data = bytes.as_slice();
    let (kind, brands) = next_box(&mut data)?;
    if kind != b"ftyp"
        || brands.len() < 8
        || !matches!(brands.get(..4)?, b"isom" | b"mp41" | b"mp42")
    {
        return None;
    }
    let mut movie = None;
    let mut media_data = Vec::new();
    let mut fragmented = false;
    while !data.is_empty() {
        match next_box(&mut data)? {
            (b"moov", body) if movie.is_none() => movie = Some(body),
            (b"moov", _) => return None,
            (b"mdat", body) if !body.is_empty() => {
                let end = bytes.len() - data.len();
                media_data.push(end - body.len()..end);
            }
            (b"moof", _) => fragmented = true,
            _ => {}
        }
    }
    let movie = movie.filter(|_| !media_data.is_empty())?;
    let header = child(movie, b"mvhd")?;
    let (scale, ticks) = match header.first()? {
        0 => (word(header, 12)?, u64::from(word(header, 16)?)),
        1 => (
            word(header, 20)?,
            u64::from_be_bytes(header.get(24..32)?.try_into().ok()?),
        ),
        _ => return None,
    };
    let movie_duration_ms =
        u32::try_from(ticks.checked_mul(1000)?.checked_div(u64::from(scale))?).ok()?;
    let track = video_track(movie)?;
    let dimensions = child(track, b"tkhd")?;
    if dimensions.len() < 84 {
        return None;
    }
    let width = word(dimensions, dimensions.len() - 8)? >> 16;
    let height = word(dimensions, dimensions.len() - 4)? >> 16;
    if (width, height) != expected_size {
        return None;
    }
    let media = child(track, b"mdia")?;
    let media_header = child(media, b"mdhd")?;
    let media_scale = match media_header.first()? {
        0 => word(media_header, 12)?,
        1 => word(media_header, 20)?,
        _ => return None,
    };
    let table = child(child(media, b"minf")?, b"stbl")?;
    let descriptions = sample_descriptions(table)?;
    let sizes = sample_sizes(table)?;
    let mut sample_ticks = if sizes.count > 0 {
        verify_chunks(table, descriptions, sizes, &media_data)?
    } else {
        0
    };
    if fragmented {
        let track_id = match dimensions[0] {
            0 => word(dimensions, 12)?,
            1 => word(dimensions, 20)?,
            _ => return None,
        };
        sample_ticks = sample_ticks.checked_add(verify_fragments(
            &bytes, movie, track_id, descriptions, &media_data,
        )?)?;
    }
    let sample_duration_ms = sample_ticks.checked_mul(1000)?.checked_div(u64::from(media_scale))?;
    let requested_ms = u32::from(expected_seconds) * 1000;
    // An edit can trim encoded footage, so the sample duration only needs a lower bound.
    if sample_ticks == 0 || sample_duration_ms < u64::from(requested_ms.saturating_sub(DURATION_TOLERANCE_MS)) {
        return None;
    }
    let duration_ms = if fragmented && ticks == 0 {
        u32::try_from(sample_duration_ms).ok()?
    } else {
        movie_duration_ms
    };
    if duration_ms.abs_diff(requested_ms) > DURATION_TOLERANCE_MS {
        return None;
    }
    Some(FetchedVideo {
        width,
        height,
        duration_ms,
        bytes,
        provider_reported_seed: None,
    })
}

fn sample_descriptions(table: &[u8]) -> Option<u32> {
    let descriptions = child(table, b"stsd")?;
    let count = word(descriptions, 4)?;
    let mut entries = descriptions.get(8..)?;
    if count == 0 || count as usize > entries.len() / 86 {
        return None;
    }
    for _ in 0..count {
        let (_, entry) = next_box(&mut entries)?;
        if entry.len() < 78 {
            return None;
        }
    }
    entries.is_empty().then_some(count)
}

struct SampleSizes<'a> {
    count: usize,
    fixed: usize,
    bits: usize,
    entries: &'a [u8],
}

fn sample_sizes(table: &[u8]) -> Option<SampleSizes<'_>> {
    let (body, fixed, bits) = match (child(table, b"stsz"), child(table, b"stz2")) {
        (Some(body), None) => (body, word(body, 4)? as usize, 32),
        (None, Some(body)) => {
            let bits = usize::from(*body.get(7)?);
            if !matches!(bits, 4 | 8 | 16) {
                return None;
            }
            (body, 0, bits)
        }
        _ => return None,
    };
    let count = word(body, 8)? as usize;
    let entries = body.get(12..)?;
    let length = if fixed == 0 {
        count.checked_mul(bits)?.div_ceil(8)
    } else {
        0
    };
    (entries.len() == length).then_some(SampleSizes {
        count,
        fixed,
        bits,
        entries,
    })
}

impl SampleSizes<'_> {
    fn bytes(&self, start: usize, end: usize) -> Option<usize> {
        if end > self.count {
            return None;
        }
        if self.fixed > 0 {
            return (end - start).checked_mul(self.fixed);
        }
        let mut total = 0usize;
        for index in start..end {
            let size = match self.bits {
                4 => usize::from((self.entries[index / 2] >> (4 * (1 - index % 2))) & 15),
                8 => usize::from(self.entries[index]),
                16 => usize::from(u16::from_be_bytes(
                    self.entries
                        .get(index * 2..index * 2 + 2)?
                        .try_into()
                        .ok()?,
                )),
                32 => word(self.entries, index * 4)? as usize,
                _ => return None,
            };
            total = total.checked_add(size)?;
        }
        Some(total)
    }
}

fn rows<const N: usize>(body: &[u8]) -> Option<&[[u8; N]]> {
    let count = word(body, 4)? as usize;
    let (entries, tail) = body.get(8..)?.as_chunks();
    (entries.len() == count && tail.is_empty()).then_some(entries)
}

fn verify_chunks(
    table: &[u8],
    descriptions: u32,
    sizes: SampleSizes<'_>,
    media_data: &[Range<usize>],
) -> Option<u64> {
    let timing = rows::<8>(child(table, b"stts")?)?;
    let (timed_samples, duration_ticks) = timing.iter().try_fold((0usize, 0u64), |(samples, ticks), timing| {
        let count = word(timing, 0)?;
        let delta = word(timing, 4)?;
        Some((samples.checked_add(count as usize)?, ticks.checked_add(u64::from(count) * u64::from(delta))?))
    })?;
    if timed_samples != sizes.count {
        return None;
    }
    let mappings = rows::<12>(child(table, b"stsc")?)?;
    let (offsets, width) = match (child(table, b"stco"), child(table, b"co64")) {
        (Some(body), None) => (body, 4),
        (None, Some(body)) => (body, 8),
        _ => return None,
    };
    let chunk_count = word(offsets, 4)? as usize;
    let offsets = offsets.get(8..)?;
    if chunk_count == 0
        || offsets.len() != chunk_count.checked_mul(width)?
        || word(mappings.first()?, 0)? != 1
    {
        return None;
    }
    let mut sample = 0usize;
    let mut has_payload = false;
    for (index, mapping) in mappings.iter().enumerate() {
        let first = (word(mapping, 0)? as usize).checked_sub(1)?;
        let stop = match mappings.get(index + 1) {
            Some(next) => (word(next, 0)? as usize).checked_sub(1)?,
            None => chunk_count,
        };
        let per_chunk = word(mapping, 4)? as usize;
        if first >= stop
            || stop > chunk_count
            || per_chunk == 0
            || !(1..=descriptions).contains(&word(mapping, 8)?)
        {
            return None;
        }
        for chunk in first..stop {
            let offset = if width == 4 {
                word(offsets, chunk * 4)? as usize
            } else {
                usize::try_from(u64::from_be_bytes(
                    offsets.get(chunk * 8..chunk * 8 + 8)?.try_into().ok()?,
                ))
                .ok()?
            };
            let end_sample = sample.checked_add(per_chunk)?;
            let length = sizes.bytes(sample, end_sample)?;
            media_data_end(media_data, offset, length)?;
            has_payload |= length > 0;
            sample = end_sample;
        }
    }
    (has_payload && sample == sizes.count).then_some(duration_ticks)
}

fn media_data_end(media_data: &[Range<usize>], offset: usize, length: usize) -> Option<usize> {
    let range = media_data.get(media_data.partition_point(|range| range.end <= offset))?;
    let end = offset.checked_add(length)?;
    (range.start <= offset && end <= range.end).then_some(end)
}

struct FragmentDefaults {
    description: u32,
    sample_size: usize,
    sample_duration: u32,
}

fn fragment_defaults(movie: &[u8]) -> Option<HashMap<u32, FragmentDefaults>> {
    let mut extends = child(movie, b"mvex")?;
    let mut defaults = HashMap::new();
    while !extends.is_empty() {
        let (kind, track) = next_box(&mut extends)?;
        if kind != b"trex" {
            continue;
        }
        if track.len() != 24 || word(track, 0)? != 0 {
            return None;
        }
        let id = word(track, 4)?;
        let description = word(track, 8)?;
        let sample_duration = word(track, 12)?;
        let sample_size = word(track, 16)? as usize;
        if id == 0 || defaults.insert(id, FragmentDefaults { description, sample_size, sample_duration }).is_some() {
            return None;
        }
    }
    Some(defaults)
}

fn verify_fragments(
    bytes: &[u8],
    movie: &[u8],
    video_track_id: u32,
    descriptions: u32,
    media_data: &[Range<usize>],
) -> Option<u64> {
    let defaults = fragment_defaults(movie)?;
    let mut data = bytes;
    let mut video_ticks = 0u64;
    while !data.is_empty() {
        let fragment_start = bytes.len() - data.len();
        let (kind, mut fragment) = next_box(&mut data)?;
        if kind != b"moof" {
            continue;
        }
        // Without an explicit base, the first track uses the moof start and
        // later tracks continue from the preceding track's data.
        let mut implicit_base = fragment_start;
        while !fragment.is_empty() {
            let (kind, mut track) = next_box(&mut fragment)?;
            if kind != b"traf" {
                continue;
            }
            let header = child(track, b"tfhd")?;
            let flags = word(header, 0)?;
            let track_id = word(header, 4)?;
            let defaults = defaults.get(&track_id)?;
            let explicit_base = flags & 1 != 0;
            let base_field_end = if explicit_base { 16 } else { 8 };
            if flags & !0x0003_003b != 0
                || header.len() != base_field_end + (flags & 0x3a).count_ones() as usize * 4
            {
                return None;
            }
            let base = if explicit_base {
                usize::try_from(u64::from_be_bytes(header[8..16].try_into().ok()?)).ok()?
            } else if flags & 0x0002_0000 != 0 {
                fragment_start
            } else {
                implicit_base
            };
            let description = if flags & 2 != 0 {
                word(header, base_field_end)?
            } else {
                defaults.description
            };
            let duration_offset = base_field_end + usize::from(flags & 2 != 0) * 4;
            let default_duration = if flags & 8 != 0 {
                word(header, duration_offset)?
            } else {
                defaults.sample_duration
            };
            let size_offset = base_field_end + (flags & 0x0a).count_ones() as usize * 4;
            let default_size = if flags & 0x10 != 0 {
                word(header, size_offset)? as usize
            } else {
                defaults.sample_size
            };
            let is_video = track_id == video_track_id;
            if description == 0 || (is_video && description > descriptions) {
                return None;
            }
            let mut previous_end = None;
            while !track.is_empty() {
                let (kind, run) = next_box(&mut track)?;
                if kind != b"trun" {
                    continue;
                }
                let count = word(run, 4)? as usize;
                if flags & 0x0001_0000 != 0 && count != 0 {
                    return None;
                }
                let run = fragment_run(run, count, default_size, default_duration)?;
                if is_video && count > 0 && run.length == 0 {
                    return None;
                }
                let offset = match run.relative_offset {
                    Some(offset) => base.checked_add_signed(offset as isize)?,
                    None => previous_end.unwrap_or(base),
                };
                if run.length > 0 {
                    previous_end = Some(media_data_end(media_data, offset, run.length)?);
                    if is_video {
                        video_ticks = video_ticks.checked_add(run.duration_ticks)?;
                    }
                } else {
                    previous_end = Some(offset);
                }
            }
            if let Some(end) = previous_end {
                implicit_base = end;
            }
        }
    }
    Some(video_ticks)
}

struct FragmentRun {
    relative_offset: Option<i32>,
    length: usize,
    duration_ticks: u64,
}

fn fragment_run(
    run: &[u8],
    count: usize,
    default_size: usize,
    default_duration: u32,
) -> Option<FragmentRun> {
    let flags = word(run, 0)?;
    if flags & !0x0100_0f05 != 0 {
        return None;
    }
    let row_width = (flags & 0xf00).count_ones() as usize * 4;
    let entries_start = 8 + (flags & 5).count_ones() as usize * 4;
    let entries = run.get(entries_start..)?;
    if entries.len() != count.checked_mul(row_width)? {
        return None;
    }
    let relative_offset = if flags & 1 != 0 { Some(word(run, 8)? as i32) } else { None };
    let sample_sizes_present = flags & 0x200 != 0;
    let sample_durations_present = flags & 0x100 != 0;
    let mut length = if sample_sizes_present { 0 } else { count.checked_mul(default_size)? };
    let mut duration_ticks = if sample_durations_present {
        0
    } else {
        (count as u64).checked_mul(u64::from(default_duration))?
    };
    if sample_durations_present || sample_sizes_present {
        let size_offset = usize::from(sample_durations_present) * 4;
        for row in entries.chunks_exact(row_width) {
            if sample_durations_present {
                duration_ticks = duration_ticks.checked_add(u64::from(word(row, 0)?))?;
            }
            if sample_sizes_present {
                length = length.checked_add(word(row, size_offset)? as usize)?;
            }
        }
    }
    Some(FragmentRun { relative_offset, length, duration_ticks })
}

fn video_track(mut movie: &[u8]) -> Option<&[u8]> {
    while !movie.is_empty() {
        let (kind, track) = next_box(&mut movie)?;
        if kind == b"trak"
            && child(track, b"mdia")
                .and_then(|media| child(media, b"hdlr"))
                .and_then(|handler| handler.get(8..12))
                == Some(b"vide")
        {
            return Some(track);
        }
    }
    None
}

fn child<'a>(mut data: &'a [u8], wanted: &[u8; 4]) -> Option<&'a [u8]> {
    while !data.is_empty() {
        let (kind, body) = next_box(&mut data)?;
        if kind == wanted {
            return Some(body);
        }
    }
    None
}

fn next_box<'a>(data: &mut &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
    let kind = data.get(4..8)?;
    let (length, header) = match word(data, 0)? {
        0 => (data.len(), 8),
        1 => (
            usize::try_from(u64::from_be_bytes(data.get(8..16)?.try_into().ok()?)).ok()?,
            16,
        ),
        length => (usize::try_from(length).ok()?, 8),
    };
    let body = data.get(header..length)?;
    *data = data.get(length..)?;
    Some((kind, body))
}

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}
