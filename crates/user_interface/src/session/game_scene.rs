//! The scene of the elements over the running game.

use gui::{Color, FontId, Fonts, Scene, SlugData};
use sdl3_backend::{Overlay, fitted_destination};

use super::access_lights::AccessLights;

/// The scene of the elements over the running game. It keeps its memory between frames.
///
/// The elements round their sizes to whole physical pixels. The scene takes these pixels at
/// scale 1.
pub(crate) struct GameScene {
    /// The draw items of the visible elements.
    scene: Scene,
    /// The empty glyph and path data of a scene without fonts.
    slug: SlugData,
}

impl GameScene {
    /// An empty scene.
    pub(crate) fn new() -> Self {
        Self {
            scene: Scene::new(),
            slug: SlugData::default(),
        }
    }

    /// Draws `lights` for an output of `output_size` pixels that shows a picture with
    /// `aspect_ratio`. `display_scale` is the count of physical pixels per logical unit. The
    /// text takes its glyphs from the font family of `fonts`. Without fonts the scene has no
    /// text. Returns `None` when no element is visible.
    ///
    /// The overlay refers to the glyph data of `fonts` with and without text. The reference
    /// stays the same between frames and causes no repeated upload.
    pub(crate) fn draw<'a>(
        &'a mut self,
        lights: AccessLights,
        output_size: (u32, u32),
        aspect_ratio: f64,
        display_scale: f32,
        mut fonts: Option<(&'a mut Fonts, FontId)>,
    ) -> Option<Overlay<'a>> {
        if lights.is_dark() {
            return None;
        }
        let (output_width, output_height) = output_size;
        let picture = fitted_destination(output_width, output_height, aspect_ratio);
        let light_layout = lights.layout(output_size, picture, display_scale);

        self.scene.begin(1.0, Color::TRANSPARENT);
        let light_fonts = fonts.as_mut().map(|(fonts, font)| (&mut **fonts, *font));
        lights.draw(&mut self.scene, &light_layout, light_fonts);
        self.scene.finish();

        Some(Overlay {
            scene: &self.scene,
            slug: fonts.map_or(&self.slug, |(fonts, _)| fonts.slug()),
        })
    }
}

#[cfg(test)]
mod tests {
    use gui::Rasterizer;
    use test_support::allocation::count_allocations;

    use super::*;
    use crate::gui_test_support::repository_font;

    /// The aspect ratio of the picture in the tests.
    const ASPECT_RATIO: f64 = 4.0 / 3.0;

    /// The number of access lights.
    const LIGHT_COUNT: usize = 3;

    /// The number of letters in the labels `FDD`, `HDD` and `CD`.
    const LABEL_LETTERS: usize = 8;

    /// The font of the repository.
    fn repository_fonts() -> (Fonts, FontId) {
        let mut fonts = Fonts::new();
        let font = fonts
            .add(repository_font())
            .expect("the repository font parses");
        (fonts, font)
    }

    #[test]
    fn dark_lights_draw_no_overlay() {
        let mut game_scene = GameScene::new();
        let overlay = game_scene.draw(
            AccessLights::default(),
            (1920, 1080),
            ASPECT_RATIO,
            1.0,
            None,
        );
        assert!(overlay.is_none());
    }

    /// Verifies that the last light ends at the margin from the corner of the window in a wide
    /// border, and at the margin and the outline from the corner of the picture in a thin one.
    #[test]
    fn the_lights_follow_the_fitted_picture() {
        for ((width, height), (right, bottom)) in [
            ((1920, 1080), (1920 - 8, 1080 - 8)),
            ((1000, 760), (1000 - 10, 755 - 10)),
        ] {
            let mut game_scene = GameScene::new();
            let overlay = game_scene
                .draw(
                    AccessLights::ALL_SMALL,
                    (width, height),
                    ASPECT_RATIO,
                    1.0,
                    None,
                )
                .expect("the lights are lit");
            let mut output = vec![0; width as usize * height as usize * 4];
            Rasterizer::with_thread_count(1).rasterize(
                overlay.scene,
                overlay.slug,
                width,
                height,
                &mut output,
            );
            let pixels = output.as_chunks::<4>().0;
            let pixel = |x: u32, y: u32| pixels[(y * width + x) as usize];
            let light = [40, 220, 60, 255];
            assert_eq!(pixel(right - 1, bottom - 1), light);
            assert_ne!(pixel(right, bottom - 1), light);
            assert_ne!(pixel(right - 1, bottom), light);
        }
    }

    #[test]
    fn the_overlay_refers_to_the_glyph_data_of_the_fonts_without_text() {
        let (mut fonts, font) = repository_fonts();
        let identity = fonts.slug().identity();
        let mut game_scene = GameScene::new();
        let overlay = game_scene
            .draw(
                AccessLights::ALL_SMALL,
                (1280, 960),
                ASPECT_RATIO,
                1.0,
                Some((&mut fonts, font)),
            )
            .expect("the lights are lit");
        assert_eq!(overlay.scene.len(), LIGHT_COUNT);
        assert_eq!(overlay.slug.identity(), identity);
    }

    #[test]
    fn a_frame_after_the_first_does_not_allocate() {
        let mut game_scene = GameScene::new();
        let mut draw = || {
            game_scene
                .draw(
                    AccessLights::ALL_SMALL,
                    (1280, 960),
                    ASPECT_RATIO,
                    1.0,
                    None,
                )
                .map(|overlay| overlay.scene.len())
        };
        draw();
        let (allocations, items) = count_allocations(draw);
        assert_eq!(items, Some(LIGHT_COUNT));
        assert_eq!(allocations, 0);
    }

    #[test]
    fn a_frame_with_labels_after_the_first_does_not_allocate_or_shape() {
        let (mut fonts, font) = repository_fonts();
        let mut game_scene = GameScene::new();
        let mut draw = |fonts: &mut Fonts| {
            game_scene
                .draw(
                    AccessLights::ALL_LARGE,
                    (1280, 960),
                    ASPECT_RATIO,
                    1.0,
                    Some((fonts, font)),
                )
                .map(|overlay| overlay.scene.len())
        };
        draw(&mut fonts);
        let shaped = fonts.shaped();
        let (allocations, items) = count_allocations(|| draw(&mut fonts));
        assert_eq!(items, Some(LIGHT_COUNT + LABEL_LETTERS));
        assert_eq!(allocations, 0);
        assert_eq!(fonts.shaped(), shaped);
    }
}
