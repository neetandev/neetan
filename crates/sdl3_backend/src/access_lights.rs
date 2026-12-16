//! The access lights of the drives: their intensities, colors and placement in the window.

use crate::PixelRect;

/// The color of the floppy disk light in straight sRGB.
pub(crate) const FLOPPY_LIGHT_COLOR: [u8; 3] = [255, 40, 40];

/// The color of the hard disk light in straight sRGB.
pub(crate) const HARD_DISK_LIGHT_COLOR: [u8; 3] = [255, 200, 0];

/// The color of the CD-ROM light in straight sRGB.
pub(crate) const CDROM_LIGHT_COLOR: [u8; 3] = [40, 220, 60];

/// The color of the outline of a light over the image in straight sRGB.
pub(crate) const OUTLINE_COLOR: [u8; 3] = [0, 0, 0];

/// The opacity of the outline of a fully lit light.
pub(crate) const OUTLINE_OPACITY: f32 = 0.75;

/// The height of a light in logical units.
const LIGHT_HEIGHT: f32 = 8.0;

/// The width of a light in logical units.
const LIGHT_WIDTH: f32 = 16.0;

/// The gap between two lights in logical units.
const LIGHT_GAP: f32 = 4.0;

/// The distance of the lights from the corner in logical units.
const LIGHT_MARGIN: f32 = 8.0;

/// The width of the outline of a light over the image in logical units.
const OUTLINE_WIDTH: f32 = 1.5;

/// The number of lights.
pub(crate) const LIGHT_COUNT: usize = 3;

/// The intensity of the access light of each drive type, from 0 (dark) to 1 (fully lit), and
/// the scale of their size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AccessLights {
    /// The intensity of the floppy disk light.
    pub floppy: f32,
    /// The intensity of the hard disk light.
    pub hard_disk: f32,
    /// The intensity of the CD-ROM light.
    pub cdrom: f32,
    /// The physical pixels per logical unit of the size and the placement of the lights.
    pub scale: f32,
}

impl Default for AccessLights {
    fn default() -> Self {
        Self::DARK
    }
}

impl AccessLights {
    /// All lights dark at scale 1.
    pub const DARK: Self = Self {
        floppy: 0.0,
        hard_disk: 0.0,
        cdrom: 0.0,
        scale: 1.0,
    };

    /// Returns `true` when no light shines.
    pub fn is_dark(self) -> bool {
        !self.intensities().iter().any(|intensity| *intensity > 0.0)
    }

    /// The intensities in slot order: floppy disk, hard disk, CD-ROM.
    fn intensities(self) -> [f32; LIGHT_COUNT] {
        [self.floppy, self.hard_disk, self.cdrom]
    }
}

/// The rectangles of the three light slots in output pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LightLayout {
    /// The colored rectangle of each slot, from left to right: floppy disk, hard disk, CD-ROM.
    pub(crate) slots: [PixelRect; LIGHT_COUNT],
    /// The width of the dark outline around each slot. Zero in the black border.
    pub(crate) outline_width: u32,
}

/// One lit light to draw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LitLight {
    /// The colored rectangle in output pixels.
    pub(crate) rect: PixelRect,
    /// The width of the dark outline around the rectangle.
    pub(crate) outline_width: u32,
    /// The color in straight sRGB.
    pub(crate) color: [u8; 3],
    /// The intensity from 0 to 1. It scales the opacity of the light and of its outline.
    pub(crate) intensity: f32,
}

impl LitLight {
    /// The rectangle of the light with its outline around it.
    pub(crate) fn outlined_rect(&self) -> PixelRect {
        let rect = self.rect;
        let outline = self.outline_width;
        let x = rect.x.saturating_sub(outline);
        let y = rect.y.saturating_sub(outline);
        PixelRect {
            x,
            y,
            width: rect.x + rect.width + outline - x,
            height: rect.y + rect.height + outline - y,
        }
    }
}

/// Returns `logical` logical units in whole physical pixels at `scale`, at least one pixel.
fn physical_pixels(logical: f32, scale: f32) -> u32 {
    (logical * scale).round().max(1.0) as u32
}

/// Places the lights in the bottom right corner of an output of `output_width` x
/// `output_height` pixels that shows the frame at `frame`. The sizes are logical units times
/// `scale` physical pixels.
///
/// The lights sit in the black border when the right or the bottom border holds them with a
/// margin on both sides. Otherwise they sit over the image with a dark outline around them,
/// inset from its bottom right corner by the margin plus the outline.
pub(crate) fn place_access_lights(
    output_width: u32,
    output_height: u32,
    frame: PixelRect,
    scale: f32,
) -> LightLayout {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let height = physical_pixels(LIGHT_HEIGHT, scale);
    let width = physical_pixels(LIGHT_WIDTH, scale);
    let gap = physical_pixels(LIGHT_GAP, scale);
    let margin = physical_pixels(LIGHT_MARGIN, scale);
    let group_width = width * LIGHT_COUNT as u32 + gap * (LIGHT_COUNT as u32 - 1);

    let frame_right = frame.x + frame.width;
    let frame_bottom = frame.y + frame.height;
    let right_border = output_width.saturating_sub(frame_right);
    let bottom_border = output_height.saturating_sub(frame_bottom);
    let in_border =
        right_border >= group_width + 2 * margin || bottom_border >= height + 2 * margin;

    let (anchor_right, anchor_bottom, outline_width) = if in_border {
        (output_width, output_height, 0)
    } else {
        (
            frame_right,
            frame_bottom,
            physical_pixels(OUTLINE_WIDTH, scale),
        )
    };
    let inset = margin + outline_width;
    let left = anchor_right.saturating_sub(inset + group_width);
    let top = anchor_bottom.saturating_sub(inset + height);
    let slots = std::array::from_fn(|slot| PixelRect {
        x: left + slot as u32 * (width + gap),
        y: top,
        width,
        height,
    });
    LightLayout {
        slots,
        outline_width,
    }
}

/// The lit lights of `lights` in `layout`, in slot order. Dark lights are left out.
pub(crate) fn lit_lights(
    lights: AccessLights,
    layout: LightLayout,
) -> impl Iterator<Item = LitLight> {
    let colors = [FLOPPY_LIGHT_COLOR, HARD_DISK_LIGHT_COLOR, CDROM_LIGHT_COLOR];
    lights
        .intensities()
        .into_iter()
        .zip(colors)
        .zip(layout.slots)
        .filter(|((intensity, _), _)| *intensity > 0.0)
        .map(move |((intensity, color), rect)| LitLight {
            rect,
            outline_width: layout.outline_width,
            color,
            intensity: intensity.min(1.0),
        })
}

/// Scales the 8 bit opacity `255 * opacity * intensity` to a byte.
pub(crate) fn opacity_byte(opacity: f32, intensity: f32) -> u8 {
    (255.0 * opacity * intensity).round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fitted_destination;

    /// The layout at `scale` of an output whose frame has the aspect ratio `aspect_ratio`.
    fn layout(output_width: u32, output_height: u32, aspect_ratio: f64, scale: f32) -> LightLayout {
        let frame = fitted_destination(output_width, output_height, aspect_ratio);
        place_access_lights(output_width, output_height, frame, scale)
    }

    /// Asserts the light size `width` x `height` and the spacing `gap` of the slots in a row
    /// whose last slot ends `margin` pixels before `right` and `bottom`.
    fn assert_row(
        layout: &LightLayout,
        (width, height, gap): (u32, u32, u32),
        (right, bottom, margin): (u32, u32, u32),
    ) {
        for slot in layout.slots {
            assert_eq!((slot.width, slot.height), (width, height));
            assert_eq!(slot.y + slot.height, bottom - margin);
        }
        let [first, second, third] = layout.slots;
        assert_eq!(second.x, first.x + width + gap);
        assert_eq!(third.x, second.x + width + gap);
        assert_eq!(third.x + third.width, right - margin);
    }

    #[test]
    fn a_pillarbox_border_holds_the_lights_at_the_window_corner() {
        let layout_1x = layout(1920, 1080, 4.0 / 3.0, 1.0);
        assert_eq!(layout_1x.outline_width, 0);
        assert_row(&layout_1x, (16, 8, 4), (1920, 1080, 8));

        let layout_2x = layout(1920, 1080, 4.0 / 3.0, 2.0);
        assert_eq!(layout_2x.outline_width, 0);
        assert_row(&layout_2x, (32, 16, 8), (1920, 1080, 16));
        assert!(layout_2x.slots[0].x >= 240 + 1440 + 16);
    }

    #[test]
    fn a_letterbox_border_holds_the_lights_at_the_window_corner() {
        let layout_1x = layout(1280, 1024, 4.0 / 3.0, 1.0);
        assert_eq!(layout_1x.outline_width, 0);
        assert_row(&layout_1x, (16, 8, 4), (1280, 1024, 8));
        assert!(layout_1x.slots[0].y >= 32 + 960 + 8);

        let layout_2x = layout(1280, 1104, 4.0 / 3.0, 2.0);
        assert_eq!(layout_2x.outline_width, 0);
        assert_row(&layout_2x, (32, 16, 8), (1280, 1104, 16));
        assert!(layout_2x.slots[0].y >= 72 + 960 + 16);
    }

    #[test]
    fn a_thin_border_puts_the_lights_over_the_image_with_an_outline() {
        let layout_1x = layout(1000, 760, 4.0 / 3.0, 1.0);
        assert_eq!(layout_1x.outline_width, 2);
        assert_row(&layout_1x, (16, 8, 4), (1000, 5 + 750, 8 + 2));

        let layout_2x = layout(1280, 1024, 4.0 / 3.0, 2.0);
        assert_eq!(layout_2x.outline_width, 3);
        assert_row(&layout_2x, (32, 16, 8), (1280, 32 + 960, 16 + 3));
    }

    #[test]
    fn an_exact_fit_puts_the_lights_over_the_image_at_the_window_corner() {
        let layout_1x = layout(1600, 1200, 4.0 / 3.0, 1.0);
        assert_eq!(layout_1x.outline_width, 2);
        assert_row(&layout_1x, (16, 8, 4), (1600, 1200, 8 + 2));

        let layout_2x = layout(1600, 1200, 4.0 / 3.0, 2.0);
        assert_eq!(layout_2x.outline_width, 3);
        assert_row(&layout_2x, (32, 16, 8), (1600, 1200, 16 + 3));
    }

    #[test]
    fn the_outline_surrounds_the_light_inside_the_frame() {
        let layout = layout(1600, 1200, 4.0 / 3.0, 1.0);
        let lights = AccessLights {
            cdrom: 1.0,
            ..AccessLights::DARK
        };
        let light = lit_lights(lights, layout).next().expect("the light is lit");
        assert_eq!((light.rect.width, light.rect.height), (16, 8));
        assert_eq!(
            light.outlined_rect(),
            PixelRect {
                x: light.rect.x - 2,
                y: light.rect.y - 2,
                width: 20,
                height: 12,
            }
        );
        let outlined = light.outlined_rect();
        assert_eq!(outlined.x + outlined.width, 1600 - 8);
        assert_eq!(outlined.y + outlined.height, 1200 - 8);
    }

    #[test]
    fn an_invalid_scale_counts_as_one() {
        assert_eq!(
            layout(1920, 1080, 4.0 / 3.0, 0.0),
            layout(1920, 1080, 4.0 / 3.0, 1.0)
        );
        assert_eq!(
            layout(1920, 1080, 4.0 / 3.0, f32::NAN),
            layout(1920, 1080, 4.0 / 3.0, 1.0)
        );
    }

    #[test]
    fn the_slots_keep_their_positions_when_lights_are_dark() {
        let layout = layout(1920, 1080, 4.0 / 3.0, 1.0);
        let lights = AccessLights {
            hard_disk: 0.5,
            ..AccessLights::DARK
        };
        let lit: Vec<LitLight> = lit_lights(lights, layout).collect();
        assert_eq!(lit.len(), 1);
        assert_eq!(lit[0].rect, layout.slots[1]);
        assert_eq!(lit[0].color, HARD_DISK_LIGHT_COLOR);
        assert_eq!(lit[0].intensity, 0.5);

        let all = AccessLights {
            floppy: 1.0,
            hard_disk: 1.0,
            cdrom: 1.0,
            ..AccessLights::DARK
        };
        let colors: Vec<[u8; 3]> = lit_lights(all, layout).map(|light| light.color).collect();
        assert_eq!(
            colors,
            [FLOPPY_LIGHT_COLOR, HARD_DISK_LIGHT_COLOR, CDROM_LIGHT_COLOR]
        );
    }

    #[test]
    fn dark_lights_report_dark() {
        assert!(AccessLights::DARK.is_dark());
        assert_eq!(AccessLights::default(), AccessLights::DARK);
        assert!(
            !AccessLights {
                cdrom: 0.1,
                ..AccessLights::DARK
            }
            .is_dark()
        );
        assert_eq!(opacity_byte(1.0, 1.0), 255);
        assert_eq!(opacity_byte(0.75, 0.0), 0);
        assert_eq!(opacity_byte(1.0, 0.5), 128);
    }
}
