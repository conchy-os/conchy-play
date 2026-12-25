//! Пакеты, которые можно не декодировать по пути к месту перемотки.

use rpv_core::{Codec, Packet, StreamInfo};

/// `true`, только если от кадра в пакете точно не зависит ни один другой.
pub fn disposable(info: &StreamInfo, packet: &Packet) -> bool {
    let config = &info.extradata;
    if packet.keyframe || config.first() != Some(&1) {
        return false;
    }
    let layers = config.get(21).map_or(0, |b| b >> 3 & 7);
    let is_hevc = info.codec == Codec::Hevc;
    let prefix = match info.codec {
        Codec::H264 if config.len() >= 5 => config[4] & 3,
        Codec::Hevc if config.len() >= 22 => config[21] & 3,
        _ => return false,
    };
    let prefix = usize::from(prefix) + 1;
    let (mut data, mut picture) = (packet.data.as_slice(), false);
    while !data.is_empty() {
        let Some((size, rest)) = data.split_at_checked(prefix) else {
            return false;
        };
        let size = size.iter().fold(0, |n, &b| n << 8 | usize::from(b));
        let Some((nal, rest)) = rest.split_at_checked(size) else {
            return false;
        };
        let kind = if is_hevc {
            hevc(nal, layers)
        } else {
            h264(nal)
        };
        match kind {
            Some(is_picture) => picture |= is_picture,
            None => return false,
        }
        data = rest;
    }
    picture
}

/// `Some(true)` — ненужный кусок кадра, `Some(false)` — служебный, `None` — нужен другим.
fn h264(nal: &[u8]) -> Option<bool> {
    let head = *nal.first()?;
    match (head >> 5 & 3, head & 0x1f) {
        (0, 1) => Some(true),
        (_, 6 | 9 | 12) => Some(false),
        _ => None,
    }
}

fn hevc(nal: &[u8], layers: u8) -> Option<bool> {
    let [head, tail, ..] = nal else { return None };
    match head >> 1 & 0x3f {
        // На такой кадр могут ссылаться кадры следующих временных слоёв, если они есть.
        0 | 2 | 4 | 6 | 8 if (tail & 7) >= layers => Some(true),
        35 | 38 | 39 | 40 => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpv_core::{Rational, StreamKind};

    fn check(codec: Codec, layers: u8, nals: &[&[u8]]) -> bool {
        let mut extradata = vec![1; 23];
        extradata[4] = 3;
        extradata[21] = layers << 3 | 3;
        let info = StreamInfo {
            index: 0,
            kind: StreamKind::Video,
            codec,
            time_base: Rational { num: 1, den: 1000 },
            language: None,
            title: None,
            default: true,
            forced: false,
            extradata,
            width: 16,
            height: 16,
            sample_rate: 0,
            channels: 0,
        };
        let data = nals
            .iter()
            .flat_map(|n| {
                (n.len() as u32)
                    .to_be_bytes()
                    .into_iter()
                    .chain(n.iter().copied())
            })
            .collect();
        let packet = Packet {
            stream: 0,
            pts: None,
            dts: None,
            duration: None,
            keyframe: false,
            data,
        };
        disposable(&info, &packet)
    }

    #[test]
    fn only_unreferenced_pictures_are_skipped() {
        assert!(check(Codec::H264, 0, &[&[0x06, 1], &[0x01, 2]]));
        assert!(!check(Codec::H264, 0, &[&[0x41, 2]]), "на кадр ссылаются");
        assert!(!check(Codec::H264, 0, &[&[0x06, 1]]), "кадра нет");
        assert!(
            !check(Codec::H264, 0, &[&[0x67, 1], &[0x01, 2]]),
            "параметры"
        );
        assert!(check(Codec::Hevc, 1, &[&[0x00, 1, 0]]));
        assert!(!check(Codec::Hevc, 1, &[&[0x02, 1, 0]]));
        assert!(
            !check(Codec::Hevc, 2, &[&[0x00, 1, 0]]),
            "нижний временной слой"
        );
        assert!(check(Codec::Hevc, 2, &[&[0x00, 2, 0]]));
        assert!(!check(Codec::Vp9, 0, &[&[0x01]]));
    }
}
