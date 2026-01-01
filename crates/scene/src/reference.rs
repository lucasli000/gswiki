use crate::{GaussianSplat, SceneError};
use gswiki_domain::ContentHash;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceView {
    pub width: u32,
    pub height: u32,
    pub pixels_per_unit: u32,
}

impl ReferenceView {
    pub fn new(width: u32, height: u32, pixels_per_unit: u32) -> Result<Self, SceneError> {
        if width == 0 || height == 0 || pixels_per_unit == 0 {
            return Err(SceneError::InvalidData(
                "reference view dimensions and scale must be positive".into(),
            ));
        }
        Ok(Self {
            width,
            height,
            pixels_per_unit,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameBuffer {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl FrameBuffer {
    pub fn hash(&self) -> ContentHash {
        ContentHash::from_bytes(&self.rgba)
    }
}

/// Deterministic CPU reference renderer. Coordinates are integer milli-units,
/// depth sorting and alpha blending use explicit integer arithmetic, and the
/// output is raw RGBA8 rather than a compositor screenshot.
pub fn render_reference(
    view: ReferenceView,
    splats: &[GaussianSplat],
) -> Result<FrameBuffer, SceneError> {
    for splat in splats {
        splat.validate()?;
    }
    let pixel_count = (view.width as usize)
        .checked_mul(view.height as usize)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| SceneError::InvalidData("framebuffer size overflow".into()))?;
    let mut frame = FrameBuffer {
        width: view.width,
        height: view.height,
        rgba: vec![0; pixel_count],
    };
    let mut ordered: Vec<&GaussianSplat> = splats.iter().collect();
    ordered.sort_by(|a, b| {
        b.center_milli[2]
            .cmp(&a.center_milli[2])
            .then_with(|| a.splat_id.cmp(&b.splat_id))
    });
    for splat in ordered {
        if splat.rgba[3] == 0 {
            continue;
        }
        draw_splat(&mut frame, view, splat);
    }
    Ok(frame)
}

fn draw_splat(frame: &mut FrameBuffer, view: ReferenceView, splat: &GaussianSplat) {
    let scale = i64::from(view.pixels_per_unit);
    let center_x = i64::from(view.width) / 2 + i64::from(splat.center_milli[0]) * scale / 1000;
    let center_y = i64::from(view.height) / 2 + i64::from(splat.center_milli[1]) * scale / 1000;
    let radius_x = (i64::from(splat.radii_milli[0]) * scale / 1000).max(1);
    let radius_y = (i64::from(splat.radii_milli[1]) * scale / 1000).max(1);
    let min_x = (center_x - radius_x).max(0);
    let max_x = (center_x + radius_x).min(i64::from(view.width) - 1);
    let min_y = (center_y - radius_y).max(0);
    let max_y = (center_y + radius_y).min(i64::from(view.height) - 1);
    if min_x > max_x || min_y > max_y {
        return;
    }

    let rx_squared = i128::from(radius_x * radius_x);
    let ry_squared = i128::from(radius_y * radius_y);
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let dx = i128::from(x - center_x);
            let dy = i128::from(y - center_y);
            if dx * dx * ry_squared + dy * dy * rx_squared > rx_squared * ry_squared {
                continue;
            }
            let index = ((y * i64::from(view.width) + x) * 4) as usize;
            source_over(splat.rgba, &mut frame.rgba[index..index + 4]);
        }
    }
}

fn source_over(source: [u8; 4], destination: &mut [u8]) {
    let source_alpha = u64::from(source[3]);
    let destination_alpha = u64::from(destination[3]);
    let output_alpha = source_alpha + (destination_alpha * (255 - source_alpha) + 127) / 255;
    if output_alpha == 0 {
        destination.copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    let mut output = [0_u8; 4];
    for channel in 0..3 {
        let numerator = u64::from(source[channel]) * source_alpha * 255
            + u64::from(destination[channel]) * destination_alpha * (255 - source_alpha);
        let denominator = output_alpha * 255;
        output[channel] = ((numerator + denominator / 2) / denominator).min(255) as u8;
    }
    output[3] = output_alpha.min(255) as u8;
    destination.copy_from_slice(&output);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SceneRole;
    use gswiki_domain::{SceneObjectId, SplatId};

    fn splat(id: &str, color: [u8; 4]) -> GaussianSplat {
        GaussianSplat {
            splat_id: SplatId::from_value(format!("spl_{id}")).unwrap(),
            owner: SceneObjectId::from_value("sco_node").unwrap(),
            role: SceneRole::Main,
            center_milli: [0, 0, 0],
            radii_milli: [4000, 4000, 4000],
            rgba: color,
        }
    }

    #[test]
    fn reference_frame_is_order_independent() {
        let view = ReferenceView::new(32, 32, 1).unwrap();
        let a = splat("a", [255, 0, 0, 128]);
        let b = splat("b", [0, 0, 255, 128]);
        let first = render_reference(view, &[a.clone(), b.clone()]).unwrap();
        let second = render_reference(view, &[b, a]).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.hash().as_str().len(), 71);
    }

    #[test]
    fn opaque_splat_sets_center_pixel() {
        let view = ReferenceView::new(16, 16, 1).unwrap();
        let frame = render_reference(view, &[splat("a", [10, 20, 30, 255])]).unwrap();
        let center = ((8 * 16 + 8) * 4) as usize;
        assert_eq!(&frame.rgba[center..center + 4], &[10, 20, 30, 255]);
    }
}
