//! Кадр с процессора в память, которую видит композитор: работает на любой машине.

use std::os::fd::{FromRawFd as _, OwnedFd};

use anyhow::{Context as _, bail};
use memmap2::MmapMut;
use rpv_core::{PixelFormat, VideoFrame};

use super::color;

pub struct Memory {
    pub fd: OwnedFd,
    map: MmapMut,
}

impl Memory {
    pub fn new((width, height): (u32, u32)) -> anyhow::Result<Self> {
        let size = width as usize * height as usize * 4;
        let fd = unsafe { libc::memfd_create(c"conchy-play".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("memfd_create");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let file = std::fs::File::from(fd.try_clone()?);
        file.set_len(size as u64)?;
        Ok(Self {
            map: unsafe { MmapMut::map_mut(&file)? },
            fd,
        })
    }

    pub fn fill(&mut self, frame: &VideoFrame) -> anyhow::Result<()> {
        // Разрядность, сдвиги цветности по ширине и высоте.
        let (bits, sx, sy) = match frame.format {
            PixelFormat::Yuv420p | PixelFormat::Nv12 => (8, 1, 1),
            PixelFormat::Yuv420p10 | PixelFormat::P010 => (10, 1, 1),
            PixelFormat::Yuv420p12 => (12, 1, 1),
            PixelFormat::Yuv422p => (8, 1, 0),
            PixelFormat::Yuv422p10 => (10, 1, 0),
            PixelFormat::Yuv422p12 => (12, 1, 0),
            PixelFormat::Yuv440p => (8, 0, 1),
            PixelFormat::Yuv440p10 => (10, 0, 1),
            PixelFormat::Yuv440p12 => (12, 0, 1),
            PixelFormat::Yuv444p => (8, 0, 0),
            PixelFormat::Yuv444p10 => (10, 0, 0),
            PixelFormat::Yuv444p12 => (12, 0, 0),
            other => bail!("pixel format {other:?}"),
        };
        let (width, height) = (frame.width as usize, frame.height as usize);
        // Целые числа с 13 битами дроби: компилятор превращает цикл в векторный.
        let max = ((1u32 << bits) - 1) as f32;
        let fixed = |v: f32| (v * 8192.0).round() as i32;
        let rows = color::rows(frame.color, frame.height, bits).map(|r| {
            let scale = 255.0 / max;
            [
                fixed(r[0] * scale),
                fixed(r[1] * scale),
                fixed(r[2] * scale),
                fixed(r[3] * 255.0) + 4096,
            ]
        });
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(6));
        let lines = height.div_ceil(threads).max(1);
        std::thread::scope(|scope| {
            for (part, out) in self.map.chunks_mut(lines * width * 4).enumerate() {
                scope.spawn(move || {
                    let mut line = [vec![0i32; width], vec![0i32; width], vec![0i32; width]];
                    for (i, out) in out.chunks_exact_mut(width * 4).enumerate() {
                        let y = part * lines + i;
                        if matches!(frame.format, PixelFormat::Nv12 | PixelFormat::P010) {
                            let [l, u, v] = &mut line;
                            let (a, b) = (&frame.planes[0], &frame.planes[1]);
                            unpack_biplanar(
                                &a.data[y * a.stride..],
                                &b.data[(y / 2) * b.stride..],
                                l,
                                u,
                                v,
                                bits == 10,
                            );
                        } else {
                            for (p, line) in line.iter_mut().enumerate() {
                                let plane = &frame.planes[p];
                                let (sx, y) = if p == 0 { (0, y) } else { (sx, y >> sy) };
                                unpack(&plane.data[y * plane.stride..], line, bits > 8, sx);
                            }
                        }
                        let [l, u, v] = &line;
                        for (((out, &l), &u), &v) in
                            out.as_chunks_mut::<4>().0.iter_mut().zip(l).zip(u).zip(v)
                        {
                            let [r, g, b] = rows.map(|c| {
                                ((c[0] * l + c[1] * u + c[2] * v + c[3]) >> 13).clamp(0, 255) as u8
                            });
                            *out = [b, g, r, 255];
                        }
                    }
                });
            }
        });
        Ok(())
    }
}

// В NV12 и P010 цветность чередуется UV. Десять бит P010 лежат в старших разрядах.
fn unpack_biplanar(y: &[u8], uv: &[u8], l: &mut [i32], u: &mut [i32], v: &mut [i32], wide: bool) {
    let get = |data: &[u8], i: usize| {
        if wide {
            i32::from(u16::from_le_bytes([data[i * 2], data[i * 2 + 1]]) >> 6)
        } else {
            i32::from(data[i])
        }
    };
    for (i, p) in l.iter_mut().enumerate() {
        *p = get(y, i);
    }
    for (i, (a, b)) in u.chunks_mut(2).zip(v.chunks_mut(2)).enumerate() {
        a.fill(get(uv, i * 2));
        b.fill(get(uv, i * 2 + 1));
    }
}

fn unpack(from: &[u8], to: &mut [i32], wide: bool, shift: usize) {
    let sample = |i: usize| {
        if wide {
            i32::from(u16::from_le_bytes([from[i * 2], from[i * 2 + 1]]))
        } else {
            i32::from(from[i])
        }
    };
    if shift == 0 {
        for (i, to) in to.iter_mut().enumerate() {
            *to = sample(i);
        }
    } else {
        for (i, pair) in to.chunks_mut(2).enumerate() {
            pair.fill(sample(i));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpv_core::{ColorInfo, Plane, VideoFrameParts};

    #[test]
    fn biplanar_odd_width_and_high_bits() {
        let (mut l, mut u, mut v) = ([0; 3], [0; 3], [0; 3]);
        unpack_biplanar(&[1, 2, 3], &[4, 5, 6, 7], &mut l, &mut u, &mut v, false);
        assert_eq!((l, u, v), ([1, 2, 3], [4, 4, 6], [5, 5, 7]));
        let packed = |s: &[u16]| {
            s.iter()
                .flat_map(|x| (x << 6 | 7).to_le_bytes())
                .collect::<Vec<_>>()
        };
        unpack_biplanar(
            &packed(&[64, 512, 940]),
            &packed(&[500, 511, 789, 1023]),
            &mut l,
            &mut u,
            &mut v,
            true,
        );
        assert_eq!(
            (l, u, v),
            ([64, 512, 940], [500, 500, 789], [511, 511, 1023])
        );
    }

    #[test]
    fn odd_sizes_and_ten_bits_give_the_same_white() {
        for (format, bytes, white, grey) in [
            (PixelFormat::Yuv420p, 1, 235u16, 128u16),
            (PixelFormat::Yuv420p10, 2, 940, 512),
        ] {
            let plane = |w: usize, h: usize, v: u16| Plane {
                stride: w * bytes,
                data: (0..w * h)
                    .flat_map(|_| v.to_le_bytes().into_iter().take(bytes))
                    .collect(),
            };
            let frame = VideoFrame::new(VideoFrameParts {
                pts: 0,
                width: 5,
                height: 3,
                format,
                color: ColorInfo {
                    matrix: 1,
                    primaries: 1,
                    transfer: 1,
                    full_range: false,
                },
                planes: vec![plane(5, 3, white), plane(3, 2, grey), plane(3, 2, grey)],
            });
            let mut memory = Memory::new((5, 3)).unwrap();
            memory.fill(&frame).unwrap();
            assert!(memory.map[..60].iter().all(|&b| b >= 254), "{format:?}");
        }
    }
}
