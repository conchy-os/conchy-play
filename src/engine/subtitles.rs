//! Субтитры: из дорожек файла и из файла рядом с видео. Показывается только текст.

use std::path::Path;
use std::time::Duration;

use rpv_core::Codec;

/// Сколько держать реплику, если файл не сказал.
const USUAL: Duration = Duration::from_secs(4);
/// Файл субтитров больше этого — не субтитры.
const LIMIT: u64 = 16 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cue {
    pub start: Duration,
    pub end: Duration,
    pub text: String,
}

pub fn supported(codec: &Codec) -> bool {
    matches!(
        codec,
        Codec::Srt | Codec::WebVtt | Codec::Ass | Codec::MovText
    )
}

/// Реплика из пакета дорожки.
pub fn cue(codec: &Codec, data: &[u8], start: Duration, length: Option<Duration>) -> Option<Cue> {
    let text = match codec {
        // Перед текстом его длина, после — оформление.
        Codec::MovText => {
            let (size, rest) = data.split_at_checked(2)?;
            let size = usize::from(u16::from_be_bytes([size[0], size[1]]));
            plain(&decode(rest.get(..size)?))
        }
        // Порядок, слой, стиль, имя, три отступа, эффект — и только потом текст.
        Codec::Ass => ass_text(decode(data).splitn(9, ',').nth(8)?)?,
        _ => plain(&decode(data)),
    };
    let length = length.filter(|l| !l.is_zero()).unwrap_or(USUAL);
    (!text.is_empty()).then_some(Cue {
        start,
        end: start + length,
        text,
    })
}

/// Что показывать в этот момент.
pub fn at(cues: &[Cue], now: Duration) -> Option<String> {
    let lines: Vec<_> = cues
        .iter()
        .filter(|c| c.start <= now && now < c.end)
        .map(|c| c.text.as_str())
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Субтитры рядом с видео: `фильм.srt`, `фильм.ru.srt`.
pub fn beside(video: &Path) -> Vec<(String, Vec<Cue>)> {
    let (Some(dir), Some(stem)) = (video.parent(), video.file_stem()) else {
        return Vec::new();
    };
    let stem = stem.to_string_lossy();
    let mut found: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rest = name.strip_prefix(&*stem)?;
            let (label, kind) = rest.rsplit_once('.')?;
            let known = ["srt", "vtt"].iter().any(|k| kind.eq_ignore_ascii_case(k));
            let ours = label.is_empty() || label.starts_with('.');
            let small = entry.metadata().is_ok_and(|m| m.len() < LIMIT);
            (known && ours && small).then(|| (name.clone(), entry.path()))
        })
        .collect();
    found.sort();
    found
        .into_iter()
        .filter_map(|(name, path)| {
            let cues = parse(&decode(&std::fs::read(path).ok()?));
            (!cues.is_empty()).then_some((name, cues))
        })
        .collect()
}

/// Разбирает SRT и WebVTT: блоки со строкой «начало --> конец».
fn parse(text: &str) -> Vec<Cue> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut cues: Vec<_> = text
        .split("\n\n")
        .filter_map(|block| {
            let mut lines = block.lines().skip_while(|l| !l.contains("-->"));
            let (start, end) = lines.next()?.split_once("-->")?;
            let end = end.split_whitespace().next()?;
            let text = plain(&lines.collect::<Vec<_>>().join("\n"));
            (!text.is_empty()).then_some(Cue {
                start: time(start.trim())?,
                end: time(end)?,
                text,
            })
        })
        .collect();
    cues.sort_by_key(|c| c.start);
    cues
}

/// `1:02:03,400` или `02:03.400`.
fn time(text: &str) -> Option<Duration> {
    let seconds = text.split(':').try_fold(0.0, |sum, part| {
        Some(sum * 60.0 + part.replace(',', ".").parse::<f64>().ok()?)
    })?;
    Duration::try_from_secs_f64(seconds).ok()
}

/// Старые файлы бывают в Windows-1251.
fn decode(data: &[u8]) -> String {
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    match std::str::from_utf8(data) {
        Ok(text) => text.trim_end_matches('\0').to_owned(),
        Err(_) => data
            .iter()
            .map(|&b| match b {
                0xc0..=0xff => char::from_u32(0x410 + u32::from(b) - 0xc0).unwrap_or('?'),
                0xa8 => 'Ё',
                0xb8 => 'ё',
                0x85 => '…',
                0x96 | 0x97 => '—',
                0x91 | 0x92 => '’',
                0xab | 0x93 => '«',
                0xbb | 0x94 => '»',
                0xb9 => '№',
                0xa0 => ' ',
                b if b.is_ascii() => b as char,
                _ => '?',
            })
            .collect(),
    }
}

/// Убирает теги `<i>` и вставки `{\an8}`, раскрывает частые обозначения.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(['<', '{']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let tag = match tail.as_bytes() {
            [b'{', b'\\', ..] => tail.find('}'),
            [b'<', b'/' | b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9', ..] => tail.find('>'),
            _ => None,
        };
        // Без закрывающей скобки это не тег, а обычный знак.
        let skip = tag.unwrap_or_else(|| {
            out.push_str(&tail[..1]);
            0
        });
        rest = &tail[skip + 1..];
    }
    out.push_str(rest);
    let out = out
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&");
    let lines: Vec<_> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines.join("\n")
}

/// Надписи, привязанные к месту на экране, и рисунки пропускаем: внизу они только мешают.
fn ass_text(text: &str) -> Option<String> {
    let placed = ["\\pos(", "\\move(", "\\p1", "\\p2", "\\p4", "\\clip("];
    if placed.iter().any(|tag| text.contains(tag)) {
        return None;
    }
    let text = text
        .replace("\\N", "\n")
        .replace("\\n", "\n")
        .replace("\\h", " ");
    Some(plain(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(f64) -> Duration = Duration::from_secs_f64;

    #[test]
    fn srt_and_vtt_files_are_read() {
        let srt = "\u{feff}1\r\n00:00:01,500 --> 00:00:03,000\r\n<i>Привет,</i>\r\nмир\r\n\r\n2\r\n01:00:00,000 --> 01:00:01,000\r\n5 < 6\r\n";
        let cues = parse(&decode(srt.as_bytes()));
        assert_eq!(cues.len(), 2);
        assert_eq!((cues[0].start, cues[0].end), (S(1.5), S(3.0)));
        assert_eq!(cues[0].text, "Привет,\nмир");
        assert_eq!((cues[1].start, cues[1].text.as_str()), (S(3600.0), "5 < 6"));
        let vtt = "WEBVTT\n\nintro\n00:02.000 --> 00:04.000 line:80%\n<c.red>Hi &amp; bye</c>\n";
        assert_eq!(parse(vtt)[0].text, "Hi & bye");
    }

    #[test]
    fn windows_encoding_is_readable() {
        assert_eq!(decode(&[0xcf, 0xf0, 0xe8, 0xe2, 0xe5, 0xf2]), "Привет");
    }

    #[test]
    fn packets_of_every_kind_become_text() {
        let get = |codec, data: &[u8]| cue(&codec, data, S(1.0), None).map(|c| c.text);
        assert_eq!(get(Codec::Srt, b"<b>Hi</b>").as_deref(), Some("Hi"));
        assert_eq!(
            get(Codec::MovText, b"\0\x02Hi\0\0styl").as_deref(),
            Some("Hi")
        );
        assert_eq!(get(Codec::MovText, b"\0\0"), None);
        let line = b"0,0,Default,,0,0,0,,{\\i1}One, two{\\i0}\\Nthree";
        assert_eq!(get(Codec::Ass, line).as_deref(), Some("One, two\nthree"));
        assert_eq!(get(Codec::Ass, b"0,0,S,,0,0,0,,{\\pos(1,2)}Sign"), None);
    }

    #[test]
    fn overlapping_cues_are_shown_together_and_end_on_time() {
        let c = |a, b, t: &str| Cue {
            start: S(a),
            end: S(b),
            text: t.into(),
        };
        let cues = [c(1.0, 3.0, "а"), c(2.0, 4.0, "б")];
        assert_eq!(at(&cues, S(0.9)), None);
        assert_eq!(at(&cues, S(2.5)).as_deref(), Some("а\nб"));
        assert_eq!(at(&cues, S(3.0)).as_deref(), Some("б"));
        assert_eq!(at(&cues, S(4.0)), None);
    }
}
