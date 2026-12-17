//! PC-88 renderer tests: graphics-mode rasterization and text/graphics compositing.

use software_renderer::{GraphicsMode88, Pc88Renderer, RenderInputs88, pc88::PC88_WIDTH};

const PLANE_BYTES: usize = 0x4000;
const ANK_FONT_OFFSET: usize = 0x1000;

/// Returns the RGB triple at pixel (x, y) in the packed RGBA framebuffer.
fn pixel(framebuffer: &[u8], x: usize, y: usize) -> [u8; 3] {
    let index = (y * PC88_WIDTH + x) * 4;
    [
        framebuffer[index],
        framebuffer[index + 1],
        framebuffer[index + 2],
    ]
}

/// A small graphics palette where pen N maps to a distinct, recognizable color.
fn graphics_palette() -> [[u8; 3]; 8] {
    [
        [0, 0, 0],       // 0
        [0, 0, 255],     // 1 blue
        [255, 0, 0],     // 2 red
        [255, 0, 255],   // 3 magenta
        [0, 255, 0],     // 4 green
        [0, 255, 255],   // 5 cyan
        [255, 255, 0],   // 6 yellow
        [255, 255, 255], // 7 white
    ]
}

#[test]
fn color8_combines_three_planes_into_pen_index() {
    let mut renderer = Pc88Renderer::new(&[]);
    let mut blue = vec![0u8; PLANE_BYTES];
    let mut red = vec![0u8; PLANE_BYTES];
    let mut green = vec![0u8; PLANE_BYTES];

    // Leftmost pixel: blue only -> pen 1. Second pixel: blue+red+green -> pen 7.
    blue[0] = 0b1100_0000;
    red[0] = 0b0100_0000;
    green[0] = 0b0100_0000;

    let inputs = RenderInputs88 {
        text_codes: &[],
        text_attrib: &[],
        columns: 80,
        rows: 25,
        char_height: 8,
        width_40col: false,
        color_mode: true,
        text_enabled: false,
        background_rgb: [10, 20, 30],
        graphics_enabled: true,
        graphics_mode: GraphicsMode88::Color8,
        line_400: false,
        gvram_blue: &blue,
        gvram_red: &red,
        gvram_green: &green,
        graphics_palette: graphics_palette(),
        palette_mode: false,
        plane_disable: 0,
        width: 640,
        height: 200,
    };
    renderer.render(&inputs);
    let framebuffer = renderer.framebuffer();

    assert_eq!(pixel(framebuffer, 0, 0), [0, 0, 255], "pen 1 (blue)");
    assert_eq!(pixel(framebuffer, 1, 0), [255, 255, 255], "pen 7 (white)");
    assert_eq!(
        pixel(framebuffer, 2, 0),
        [0, 0, 0],
        "pen 0 (black) in 8-color"
    );
}

#[test]
fn attrib200_colors_mask_by_text_attribute_and_honors_reverse() {
    let mut renderer = Pc88Renderer::new(&[]);
    let mut blue = vec![0u8; PLANE_BYTES];
    let red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];

    // Row 0: top two pixels set in the mask.
    blue[0] = 0b1100_0000;

    let mut attrib = vec![0u8; 25 * 80];
    attrib[0] = 3 << 5; // cell (0,0): color 3 (magenta), no reverse
    attrib[80] = (5 << 5) | 0x01; // cell (1,0): color 5 (cyan), reverse

    // Row for char row 1 starts at scanline char_height (8); set its mask bit 0.
    blue[8 * 10] = 0b0000_0000; // leave row 8 mask empty so reverse fills it

    let inputs = RenderInputs88 {
        text_codes: &[],
        text_attrib: &attrib,
        columns: 80,
        rows: 25,
        char_height: 8,
        width_40col: false,
        color_mode: true,
        text_enabled: false,
        background_rgb: [10, 20, 30],
        graphics_enabled: true,
        graphics_mode: GraphicsMode88::Attrib200,
        line_400: false,
        gvram_blue: &blue,
        gvram_red: &red,
        gvram_green: &green,
        graphics_palette: graphics_palette(),
        palette_mode: false,
        plane_disable: 0,
        width: 640,
        height: 200,
    };
    renderer.render(&inputs);
    let framebuffer = renderer.framebuffer();

    // Mask set -> text color 3 (magenta); mask clear -> background (pen 0).
    assert_eq!(pixel(framebuffer, 0, 0), [255, 0, 255], "mask set, color 3");
    assert_eq!(
        pixel(framebuffer, 2, 0),
        [10, 20, 30],
        "mask clear -> background"
    );

    // Char row 1 (scanline 8): mask byte is 0, reverse inverts it to all-set, so
    // every pixel takes the cell color 5 (cyan).
    assert_eq!(
        pixel(framebuffer, 0, 8),
        [0, 255, 255],
        "reverse fills with color 5"
    );
    assert_eq!(
        pixel(framebuffer, 7, 8),
        [0, 255, 255],
        "reverse fills with color 5"
    );
}

#[test]
fn attrib400_switches_plane_at_half_screen() {
    let mut renderer = Pc88Renderer::new(&[]);
    let mut blue = vec![0u8; PLANE_BYTES];
    let mut red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];

    blue[0] = 0b1000_0000; // upper half (blue), line 0 pixel 0
    red[0] = 0b1000_0000; // lower half (red), line 200 pixel 0

    let attrib = vec![0xE0u8; 25 * 80]; // all cells color 7 (white)

    let inputs = RenderInputs88 {
        text_codes: &[],
        text_attrib: &attrib,
        columns: 80,
        rows: 25,
        char_height: 8,
        width_40col: false,
        color_mode: true,
        text_enabled: false,
        background_rgb: [10, 20, 30],
        graphics_enabled: true,
        graphics_mode: GraphicsMode88::Attrib400,
        line_400: true,
        gvram_blue: &blue,
        gvram_red: &red,
        gvram_green: &green,
        graphics_palette: graphics_palette(),
        palette_mode: false,
        plane_disable: 0,
        width: 640,
        height: 400,
    };
    renderer.render(&inputs);
    let framebuffer = renderer.framebuffer();

    assert_eq!(
        pixel(framebuffer, 0, 0),
        [255, 255, 255],
        "upper half reads blue"
    );
    assert_eq!(
        pixel(framebuffer, 0, 200),
        [255, 255, 255],
        "lower half reads red"
    );
    // A pixel where the relevant plane is empty stays background.
    assert_eq!(
        pixel(framebuffer, 0, 8),
        [10, 20, 30],
        "blue empty -> background"
    );
}

#[test]
fn plane_disable_applies_in_attrib_mode_but_not_color8() {
    let mut blue = vec![0u8; PLANE_BYTES];
    blue[0] = 0b1000_0000; // line 0, pixel 0 set in the blue plane
    let red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];
    let attrib = vec![0xE0u8; 25 * 80]; // color 7 (white)

    let make = |mode, plane_disable| RenderInputs88 {
        text_codes: &[],
        text_attrib: &attrib,
        columns: 80,
        rows: 25,
        char_height: 8,
        width_40col: false,
        color_mode: true,
        text_enabled: false,
        background_rgb: [10, 20, 30],
        graphics_enabled: true,
        graphics_mode: mode,
        line_400: false,
        gvram_blue: &blue,
        gvram_red: &red,
        gvram_green: &green,
        graphics_palette: graphics_palette(),
        palette_mode: false,
        plane_disable,
        width: 640,
        height: 200,
    };

    // Attribute mode: disabling the blue plane (bit 0) drops the masked pixel to
    // the background color.
    let mut renderer = Pc88Renderer::new(&[]);
    renderer.render(&make(GraphicsMode88::Attrib200, 0x00));
    assert_eq!(
        pixel(renderer.framebuffer(), 0, 0),
        [255, 255, 255],
        "blue plane on"
    );
    renderer.render(&make(GraphicsMode88::Attrib200, 0x01));
    assert_eq!(
        pixel(renderer.framebuffer(), 0, 0),
        [10, 20, 30],
        "blue plane disabled"
    );

    // 8-color mode ignores the plane-disable flags.
    renderer.render(&make(GraphicsMode88::Color8, 0x01));
    assert_eq!(
        pixel(renderer.framebuffer(), 0, 0),
        [0, 0, 255],
        "Color8 ignores disable"
    );
}

#[test]
fn text_has_priority_over_graphics_and_graphics_shows_through() {
    // A font where glyph 0x41 ('A') lights only the top-left pixel of row 0.
    let mut font = vec![0u8; ANK_FONT_OFFSET + 0x800];
    font[ANK_FONT_OFFSET + 0x41 * 8] = 0b1000_0000;
    let mut renderer = Pc88Renderer::new(&font);

    // Graphics: every pixel pen 1 (blue) in 8-color mode.
    let blue = vec![0xFFu8; PLANE_BYTES];
    let red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];

    let mut codes = vec![0u8; 25 * 80];
    let mut attrib = vec![0u8; 25 * 80];
    codes[0] = 0x41;
    attrib[0] = 0xE0; // color 7 (white), not semigraphics

    let inputs = RenderInputs88 {
        text_codes: &codes,
        text_attrib: &attrib,
        columns: 80,
        rows: 25,
        char_height: 8,
        width_40col: false,
        color_mode: true,
        text_enabled: true,
        background_rgb: [10, 20, 30],
        graphics_enabled: true,
        graphics_mode: GraphicsMode88::Color8,
        line_400: false,
        gvram_blue: &blue,
        gvram_red: &red,
        gvram_green: &green,
        graphics_palette: graphics_palette(),
        palette_mode: false,
        plane_disable: 0,
        width: 640,
        height: 200,
    };
    renderer.render(&inputs);
    let framebuffer = renderer.framebuffer();

    // Top-left pixel: text dot wins (white).
    assert_eq!(
        pixel(framebuffer, 0, 0),
        [255, 255, 255],
        "text over graphics"
    );
    // Adjacent pixel has no text dot: graphics (blue) shows through.
    assert_eq!(
        pixel(framebuffer, 1, 0),
        [0, 0, 255],
        "graphics through text 0"
    );
}

#[test]
fn black_text_dots_hide_graphics() {
    let mut renderer = Pc88Renderer::new(&[]);

    // Graphics: every pixel pen 1 (blue) in 8-color mode.
    let blue = vec![0xFFu8; PLANE_BYTES];
    let red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];

    let codes = vec![0u8; 25 * 80];
    let mut attrib = vec![0u8; 25 * 80];
    attrib[0] = 0x01; // cell (0,0): color 0 (black), reverse: every dot set
    attrib[1] = 0x00; // cell (0,1): color 0 (black), no dot set

    let inputs = RenderInputs88 {
        text_codes: &codes,
        text_attrib: &attrib,
        columns: 80,
        rows: 25,
        char_height: 8,
        width_40col: false,
        color_mode: true,
        text_enabled: true,
        background_rgb: [10, 20, 30],
        graphics_enabled: true,
        graphics_mode: GraphicsMode88::Color8,
        line_400: false,
        gvram_blue: &blue,
        gvram_red: &red,
        gvram_green: &green,
        graphics_palette: graphics_palette(),
        palette_mode: false,
        plane_disable: 0,
        width: 640,
        height: 200,
    };
    renderer.render(&inputs);
    let framebuffer = renderer.framebuffer();

    assert_eq!(
        pixel(framebuffer, 0, 0),
        [0, 0, 0],
        "black dot hides graphics"
    );
    assert_eq!(
        pixel(framebuffer, 7, 7),
        [0, 0, 0],
        "black dot hides graphics"
    );
    assert_eq!(
        pixel(framebuffer, 8, 0),
        [0, 0, 255],
        "graphics through an unset dot"
    );
}

#[test]
fn black_text_dots_take_the_background_in_analog_attribute_mode() {
    // Graphics everywhere but under cell (0,0).
    let mut blue = vec![0xFFu8; PLANE_BYTES];
    for line in 0..8 {
        blue[line * 80] = 0;
    }
    let red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];

    let mut codes = vec![0u8; 25 * 80];
    let mut attrib = vec![0xE0u8; 25 * 80]; // color 7 (white)
    codes[0] = 0xFF;
    attrib[0] = 0x10; // cell (0,0): color 0 (black), semigraphics 0xFF: every dot set

    // Graphics pen 0 differs from black, so a transparent text dot shows.
    let mut palette = graphics_palette();
    palette[0] = [40, 50, 60];

    let make = |mode, palette_mode| RenderInputs88 {
        text_codes: &codes,
        text_attrib: &attrib,
        columns: 80,
        rows: 25,
        char_height: 8,
        width_40col: false,
        color_mode: true,
        text_enabled: true,
        background_rgb: [10, 20, 30],
        graphics_enabled: true,
        graphics_mode: mode,
        line_400: false,
        gvram_blue: &blue,
        gvram_red: &red,
        gvram_green: &green,
        graphics_palette: palette,
        palette_mode,
        plane_disable: 0,
        width: 640,
        height: 200,
    };

    let mut renderer = Pc88Renderer::new(&[]);
    renderer.render(&make(GraphicsMode88::Attrib200, true));
    assert_eq!(
        pixel(renderer.framebuffer(), 0, 0),
        [10, 20, 30],
        "analog palette: background"
    );
    renderer.render(&make(GraphicsMode88::Attrib200, false));
    assert_eq!(
        pixel(renderer.framebuffer(), 0, 0),
        [0, 0, 0],
        "digital palette: black"
    );
    renderer.render(&make(GraphicsMode88::Color8, true));
    assert_eq!(
        pixel(renderer.framebuffer(), 0, 0),
        [0, 0, 0],
        "8-color mode: black"
    );
}

/// Builds the inputs of one frame with the given text cells over a blue graphics
/// layer.
fn text_over_graphics<'a>(
    codes: &'a [u8],
    attrib: &'a [u8],
    planes: (&'a [u8], &'a [u8], &'a [u8]),
    color_mode: bool,
    graphics_enabled: bool,
    graphics_mode: GraphicsMode88,
) -> RenderInputs88<'a> {
    RenderInputs88 {
        text_codes: codes,
        text_attrib: attrib,
        columns: 80,
        rows: 25,
        char_height: 8,
        width_40col: false,
        color_mode,
        text_enabled: true,
        background_rgb: [10, 20, 30],
        graphics_enabled,
        graphics_mode,
        line_400: false,
        gvram_blue: planes.0,
        gvram_red: planes.1,
        gvram_green: planes.2,
        graphics_palette: graphics_palette(),
        palette_mode: false,
        plane_disable: 0,
        width: 640,
        height: 200,
    }
}

#[test]
fn black_text_stays_black_in_monochrome_text_mode() {
    let mut renderer = Pc88Renderer::new(&[]);
    let blue = vec![0xFFu8; PLANE_BYTES];
    let red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];

    // Semigraphics code 0xFF sets every dot of the cell.
    let codes = vec![0xFFu8; 25 * 80];
    let mut attrib = vec![0u8; 25 * 80];
    attrib[0] = 0x10; // cell (0,0): color 0 (black)
    attrib[1] = (2 << 5) | 0x10; // cell (0,1): color 2 (red)

    renderer.render(&text_over_graphics(
        &codes,
        &attrib,
        (&blue, &red, &green),
        false,
        true,
        GraphicsMode88::Color8,
    ));
    let framebuffer = renderer.framebuffer();

    assert_eq!(pixel(framebuffer, 0, 0), [0, 0, 0], "color 0 stays black");
    assert_eq!(
        pixel(framebuffer, 8, 0),
        [255, 255, 255],
        "color 2 shows white"
    );
}

#[test]
fn reverse_text_over_attribute_graphics_inverts_the_graphics() {
    // Glyph 0x41 lights only the leftmost dot of its top row.
    let mut font = vec![0u8; ANK_FONT_OFFSET + 0x800];
    font[ANK_FONT_OFFSET + 0x41 * 8] = 0b1000_0000;
    let mut renderer = Pc88Renderer::new(&font);

    // Graphics: only the third dot of line 0 is set.
    let mut blue = vec![0u8; PLANE_BYTES];
    blue[0] = 0b0010_0000;
    let red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];

    let mut codes = vec![0u8; 25 * 80];
    let mut attrib = vec![0u8; 25 * 80];
    codes[0] = 0x41;
    attrib[0] = (5 << 5) | 0x01; // cell (0,0): color 5 (cyan), reverse

    renderer.render(&text_over_graphics(
        &codes,
        &attrib,
        (&blue, &red, &green),
        true,
        true,
        GraphicsMode88::Attrib200,
    ));
    let framebuffer = renderer.framebuffer();

    assert_eq!(pixel(framebuffer, 0, 0), [0, 0, 0], "glyph dot is black");
    assert_eq!(
        pixel(framebuffer, 1, 0),
        [0, 255, 255],
        "clear graphics dot inverts to the cell color"
    );
    assert_eq!(
        pixel(framebuffer, 2, 0),
        [10, 20, 30],
        "set graphics dot inverts to the background"
    );
    assert_eq!(
        pixel(framebuffer, 0, 1),
        [0, 255, 255],
        "clear graphics dot below the glyph"
    );
}

#[test]
fn reverse_text_without_attribute_graphics_inverts_the_glyph() {
    let mut font = vec![0u8; ANK_FONT_OFFSET + 0x800];
    font[ANK_FONT_OFFSET + 0x41 * 8] = 0b1000_0000;
    let mut renderer = Pc88Renderer::new(&font);

    let blue = vec![0xFFu8; PLANE_BYTES];
    let red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];

    let mut codes = vec![0u8; 25 * 80];
    let mut attrib = vec![0u8; 25 * 80];
    codes[0] = 0x41;
    attrib[0] = (5 << 5) | 0x01; // cell (0,0): color 5 (cyan), reverse

    // 8-color graphics: the glyph dot shows the graphics, the rest of the cell
    // takes the cell color.
    renderer.render(&text_over_graphics(
        &codes,
        &attrib,
        (&blue, &red, &green),
        true,
        true,
        GraphicsMode88::Color8,
    ));
    assert_eq!(
        pixel(renderer.framebuffer(), 0, 0),
        [0, 0, 255],
        "8-color: graphics through the glyph dot"
    );
    assert_eq!(
        pixel(renderer.framebuffer(), 1, 0),
        [0, 255, 255],
        "8-color: cell color around the glyph"
    );

    // Graphics layer off: the glyph dot shows the background.
    renderer.render(&text_over_graphics(
        &codes,
        &attrib,
        (&blue, &red, &green),
        true,
        false,
        GraphicsMode88::Attrib200,
    ));
    assert_eq!(
        pixel(renderer.framebuffer(), 0, 0),
        [10, 20, 30],
        "graphics off: background through the glyph dot"
    );
    assert_eq!(
        pixel(renderer.framebuffer(), 1, 0),
        [0, 255, 255],
        "graphics off: cell color around the glyph"
    );
}

#[test]
fn black_cells_draw_attribute_graphics_in_black() {
    let mut blue = vec![0u8; PLANE_BYTES];
    blue[0] = 0b1000_0000; // line 0: dot 0 set, dot 1 clear
    let red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];

    let codes = vec![0u8; 25 * 80];
    let attrib = vec![0u8; 25 * 80]; // every cell color 0 (black)

    let mut renderer = Pc88Renderer::new(&[]);
    let inputs = text_over_graphics(
        &codes,
        &attrib,
        (&blue, &red, &green),
        true,
        true,
        GraphicsMode88::Attrib200,
    );
    renderer.render(&inputs);
    assert_eq!(
        pixel(renderer.framebuffer(), 0, 0),
        [0, 0, 0],
        "digital palette: set dot is black"
    );
    assert_eq!(
        pixel(renderer.framebuffer(), 1, 0),
        [10, 20, 30],
        "digital palette: clear dot is background"
    );
}

#[test]
fn reverse_40_column_cell_inverts_the_attribute_graphics_of_both_halves() {
    let mut renderer = Pc88Renderer::new(&[]);
    let blue = vec![0u8; PLANE_BYTES];
    let red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];

    let codes = vec![0u8; 25 * 80];
    let mut attrib = vec![0u8; 25 * 80];
    attrib[0] = (5 << 5) | 0x01; // 40-column cell 0: color 5 (cyan), reverse
    attrib[1] = 2 << 5; // odd column: ignored in 40-column mode

    let mut inputs = text_over_graphics(
        &codes,
        &attrib,
        (&blue, &red, &green),
        true,
        true,
        GraphicsMode88::Attrib200,
    );
    inputs.width_40col = true;
    renderer.render(&inputs);
    let framebuffer = renderer.framebuffer();

    assert_eq!(pixel(framebuffer, 0, 0), [0, 255, 255], "left half");
    assert_eq!(pixel(framebuffer, 15, 7), [0, 255, 255], "right half");
    assert_eq!(pixel(framebuffer, 16, 0), [10, 20, 30], "next cell");
}

#[test]
fn monochrome_text_mode_draws_attribute_graphics_white() {
    let mut renderer = Pc88Renderer::new(&[]);
    let mut blue = vec![0u8; PLANE_BYTES];
    blue[0] = 0b1000_0000; // cell (0,0): dot 0 set
    blue[1] = 0b1000_0000; // cell (0,1): dot 8 set
    let red = vec![0u8; PLANE_BYTES];
    let green = vec![0u8; PLANE_BYTES];

    let codes = vec![0u8; 25 * 80];
    let mut attrib = vec![0u8; 25 * 80];
    attrib[0] = 2 << 5; // cell (0,0): color 2 (red)
    attrib[1] = 0x00; // cell (0,1): color 0 (black)

    renderer.render(&text_over_graphics(
        &codes,
        &attrib,
        (&blue, &red, &green),
        false,
        true,
        GraphicsMode88::Attrib200,
    ));
    let framebuffer = renderer.framebuffer();

    assert_eq!(
        pixel(framebuffer, 0, 0),
        [255, 255, 255],
        "colored cell is white"
    );
    assert_eq!(
        pixel(framebuffer, 8, 0),
        [0, 0, 0],
        "black cell stays black"
    );
    assert_eq!(pixel(framebuffer, 1, 0), [10, 20, 30], "clear dot");
}
