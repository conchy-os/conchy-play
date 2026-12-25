//! Перевод YUV в RGB: коэффициенты по стандарту, указанному в видео.

use rpv_core::ColorInfo;

/// Строки матрицы для (Y, U, V, 1), где компоненты — доля от максимума своей разрядности.
pub fn rows(color: ColorInfo, height: u32, bits: u32) -> [[f32; 4]; 3] {
    let (kr, kb) = match color.matrix {
        1 => (0.2126, 0.0722),
        4..=6 => (0.299, 0.114),
        9 | 10 => (0.2627, 0.0593),
        // Не указано: так же решают остальные плееры.
        _ if height >= 720 => (0.2126, 0.0722),
        _ => (0.299, 0.114),
    };
    let kg = 1.0 - kr - kb;
    let max = ((1u32 << bits) - 1) as f32;
    let step = (1u32 << (bits - 8)) as f32;
    let (black, luma, chroma) = if color.full_range {
        (0.0, 1.0, 1.0)
    } else {
        (
            16.0 * step / max,
            max / (219.0 * step),
            max / (224.0 * step),
        )
    };
    let middle = 128.0 * step / max;
    let row = |u: f32, v: f32| {
        let (u, v) = (u * chroma, v * chroma);
        [luma, u, v, -black * luma - middle * (u + v)]
    };
    [
        row(0.0, 2.0 * (1.0 - kr)),
        row(-2.0 * kb * (1.0 - kb) / kg, -2.0 * kr * (1.0 - kr) / kg),
        row(2.0 * (1.0 - kb), 0.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(yuv: [u32; 3], matrix: u8, full_range: bool, bits: u32) -> [i32; 3] {
        let color = ColorInfo {
            matrix,
            primaries: 1,
            transfer: 1,
            full_range,
        };
        let max = ((1u32 << bits) - 1) as f32;
        let [y, u, v] = yuv.map(|c| c as f32 / max);
        rows(color, 1080, bits)
            .map(|r| ((r[0] * y + r[1] * u + r[2] * v + r[3]) * 255.0).round() as i32)
    }

    #[test]
    fn black_and_white_are_exact_in_every_range_and_depth() {
        assert_eq!(rgb([16, 128, 128], 1, false, 8), [0, 0, 0]);
        assert_eq!(rgb([235, 128, 128], 1, false, 8), [255, 255, 255]);
        assert_eq!(rgb([64, 512, 512], 9, false, 10), [0, 0, 0]);
        assert_eq!(rgb([940, 512, 512], 9, false, 10), [255, 255, 255]);
        assert_eq!(rgb([255, 128, 128], 6, true, 8), [255, 255, 255]);
    }

    #[test]
    fn bt709_red_is_red() {
        let [r, g, b] = rgb([63, 102, 240], 1, false, 8);
        assert!(r >= 253 && g.abs() <= 2 && b.abs() <= 2, "{r} {g} {b}");
    }
}
