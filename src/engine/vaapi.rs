//! Запасной аппаратный декодер для Intel без подходящего Vulkan Video.
//! Контейнер, часы, звук и перемотка остаются у rpv. В libavcodec идут только
//! пакеты выбранного видеопотока. Программные форматы здесь не принимаем.

use std::{ffi::CString, fs, path::PathBuf, ptr};

use rpv_core::{
    Codec, ColorInfo, Error, Packet, PixelFormat, Plane, Result, StreamInfo, VideoFrame,
    VideoFrameParts,
};

#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    unsafe_op_in_unsafe_fn,
    clippy::all
)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/vaapi.rs"));
}
use ffi::*;

fn intel_nodes() -> impl Iterator<Item = PathBuf> {
    fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            name.to_str()?
                .strip_prefix("renderD")?
                .parse::<u32>()
                .ok()?;
            let vendor = fs::read_to_string(entry.path().join("device/vendor")).ok()?;
            (vendor.trim() == "0x8086").then(|| PathBuf::from("/dev/dri").join(name))
        })
}

// libavcodec передаёт список с завершающим AV_PIX_FMT_NONE.
// При отказе драйвера он может вызвать нас повторно без VAAPI в списке.
unsafe extern "C" fn select_format(
    _: *mut AVCodecContext,
    mut formats: *const AVPixelFormat,
) -> AVPixelFormat {
    unsafe {
        while *formats != AV_PIX_FMT_NONE {
            if *formats == AV_PIX_FMT_VAAPI {
                return AV_PIX_FMT_VAAPI;
            }
            formats = formats.add(1);
        }
    }
    AV_PIX_FMT_NONE
}

fn unsupported(reason: &str) -> Error {
    Error::Unsupported(format!("Intel VA-API: {reason}"))
}

fn check(code: i32) -> Result<()> {
    if code < 0 {
        return Err(unsupported(&format!("libavcodec ({code})")));
    }
    Ok(())
}

/// Все объекты принадлежат потоку декодера. Наружу передаём только собственные
/// копии плоскостей, поэтому пул драйвера не зависит от очереди Wayland.
pub(super) struct Decoder {
    api: Api,
    context: *mut AVCodecContext,
    packet: *mut AVPacket,
    frame: *mut AVFrame,
    output: *mut AVFrame,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // Все четыре функции допускают пустой указатель при частичном открытии.
        unsafe {
            self.api.av_frame_free(&mut self.output);
            self.api.av_frame_free(&mut self.frame);
            self.api.av_packet_free(&mut self.packet);
            self.api.avcodec_free_context(&mut self.context);
        }
    }
}

impl Decoder {
    pub fn new(info: &StreamInfo) -> Option<Box<Self>> {
        let name = match info.codec {
            Codec::H264 => c"h264",
            Codec::Hevc => c"hevc",
            Codec::Vp9 => c"vp9",
            Codec::Av1 => c"av1",
            _ => return None,
        };
        let width = i32::try_from(info.width).ok()?;
        let height = i32::try_from(info.height).ok()?;
        let extra = i32::try_from(info.extradata.len()).ok()?;
        intel_nodes().find_map(|path| {
            let node = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
            // Только ABI, для которого собраны привязки. Загрузчик держит
            // библиотеку и зависимую libavutil до освобождения контекста.
            unsafe {
                let api = Api::new(format!("libavcodec.so.{LIBAVCODEC_VERSION_MAJOR}")).ok()?;
                let codec = api.avcodec_find_decoder_by_name(name.as_ptr());
                if codec.is_null() {
                    return None;
                }
                let d = Box::new(Self {
                    context: api.avcodec_alloc_context3(codec),
                    packet: api.av_packet_alloc(),
                    frame: api.av_frame_alloc(),
                    output: api.av_frame_alloc(),
                    api,
                });
                if d.packet.is_null() || d.frame.is_null() || d.output.is_null() {
                    return None;
                }
                let ctx = d.context.as_mut()?;
                ctx.width = width;
                ctx.height = height;
                ctx.thread_count = 1;
                ctx.get_format = Some(select_format);
                if extra > 0 {
                    let len = info.extradata.len();
                    let buf = d
                        .api
                        .av_mallocz(len + AV_INPUT_BUFFER_PADDING_SIZE as usize)
                        .cast::<u8>();
                    if buf.is_null() {
                        return None;
                    }
                    ptr::copy_nonoverlapping(info.extradata.as_ptr(), buf, len);
                    ctx.extradata = buf;
                    ctx.extradata_size = extra;
                }
                // Ссылкой на устройство и extradata теперь владеет AVCodecContext.
                check(d.api.av_hwdevice_ctx_create(
                    &mut ctx.hw_device_ctx,
                    AV_HWDEVICE_TYPE_VAAPI,
                    node.as_ptr(),
                    ptr::null_mut(),
                    0,
                ))
                .ok()?;
                check(d.api.avcodec_open2(d.context, codec, ptr::null_mut())).ok()?;
                Some(d)
            }
        })
    }

    pub fn send(&mut self, packet: &Packet) -> Result<()> {
        let len = i32::try_from(packet.data.len()).map_err(|_| unsupported("packet size"))?;
        if len == 0 {
            return Ok(());
        }
        // av_new_packet выделяет в конце нулевой хвост, нужный парсерам.
        unsafe {
            check(self.api.av_new_packet(self.packet, len))?;
            let p = &mut *self.packet;
            ptr::copy_nonoverlapping(packet.data.as_ptr(), p.data, packet.data.len());
            p.pts = packet.pts.unwrap_or(i64::MIN);
            p.dts = packet.dts.unwrap_or(i64::MIN);
            p.duration = packet.duration.unwrap_or(0);
            if packet.keyframe {
                p.flags |= AV_PKT_FLAG_KEY as i32;
            }
            let sent = self.api.avcodec_send_packet(self.context, self.packet);
            self.api.av_packet_unref(self.packet);
            check(sent)
        }
    }

    pub fn finish(&mut self) -> Result<()> {
        unsafe { check(self.api.avcodec_send_packet(self.context, ptr::null())) }
    }

    pub fn flush(&mut self) {
        unsafe { self.api.avcodec_flush_buffers(self.context) }
    }

    pub fn receive(&mut self) -> Result<Option<VideoFrame>> {
        const EOF: i32 = -i32::from_le_bytes(*b"EOF ");
        unsafe {
            let code = self.api.avcodec_receive_frame(self.context, self.frame);
            if code == -libc::EAGAIN || code == EOF {
                return Ok(None);
            }
            check(code)?;
            let frame = &*self.frame;
            if frame.format != AV_PIX_FMT_VAAPI || frame.pts == i64::MIN {
                return Err(unsupported("format or timestamp"));
            }
            let color = ColorInfo {
                matrix: frame.colorspace as u8,
                primaries: frame.color_primaries as u8,
                transfer: frame.color_trc as u8,
                full_range: frame.color_range == AVCOL_RANGE_JPEG,
            };
            check(
                self.api
                    .av_hwframe_transfer_data(self.output, self.frame, 0),
            )?;
            let out = &*self.output;
            let (format, bytes) = match out.format {
                AV_PIX_FMT_NV12 => (PixelFormat::Nv12, 1),
                AV_PIX_FMT_P010LE => (PixelFormat::P010, 2),
                _ => return Err(unsupported("pixel format")),
            };
            if out.width <= 0 || out.height <= 0 {
                return Err(unsupported("frame size"));
            }
            let (w, h) = (out.width as usize, out.height as usize);
            let mut planes = Vec::with_capacity(2);
            for (p, stride, rows) in [
                (0, w * bytes, h),
                (1, w.div_ceil(2) * 2 * bytes, h.div_ceil(2)),
            ] {
                if out.data[p].is_null()
                    || out.linesize[p] < 0
                    || (out.linesize[p] as usize) < stride
                {
                    return Err(unsupported("plane stride"));
                }
                let mut data = Vec::with_capacity(stride * rows);
                for y in 0..rows {
                    // Пропускаем выравнивание драйвера, оно не часть изображения.
                    let row = out.data[p].add(y * out.linesize[p] as usize);
                    data.extend_from_slice(std::slice::from_raw_parts(row, stride));
                }
                planes.push(Plane { stride, data });
            }
            let picture = VideoFrame::new(VideoFrameParts {
                pts: frame.pts,
                width: w as u32,
                height: h as u32,
                format,
                color,
                planes,
            });
            self.api.av_frame_unref(self.frame);
            self.api.av_frame_unref(self.output);
            Ok(Some(picture))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_accepts_hardware_surfaces() {
        let choose =
            |fmt: &[AVPixelFormat]| unsafe { select_format(ptr::null_mut(), fmt.as_ptr()) };
        assert_eq!(choose(&[AV_PIX_FMT_NV12, AV_PIX_FMT_NONE]), AV_PIX_FMT_NONE);
        assert_eq!(
            choose(&[AV_PIX_FMT_NV12, AV_PIX_FMT_VAAPI, AV_PIX_FMT_NONE]),
            AV_PIX_FMT_VAAPI
        );
    }
}
