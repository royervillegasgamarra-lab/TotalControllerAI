//! Windows of the Orb on an X server. Wayland desktops run one too (XWayland), and it is the only
//! way they have for a window to say where it wants to be.

use std::sync::OnceLock;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, BackingStore, ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _,
    CreateGCAux, CreateWindowAux, Gcontext, ImageFormat, PropMode, Rectangle, StackMode,
    VisualClass, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::dpi_win32::VirtualScreen;
use crate::orb_loop::{Canvas, Label, Line, TextCanvas, label_size};

type Reply<T> = Result<T, Box<dyn std::error::Error>>;

/// What is at least this opaque is seen on desktops that cannot blend windows.
const SOLID: u8 = 72;

pub struct Display {
    pub conn: RustConnection,
    screen: usize,
    visual: u32,
    composited: bool,
}

/// One connection for every window. `None` without a screen.
pub fn display() -> Option<&'static Display> {
    static DISPLAY: OnceLock<Option<Display>> = OnceLock::new();
    DISPLAY.get_or_init(|| Display::open().ok()).as_ref()
}

impl Display {
    fn open() -> Reply<Self> {
        let (conn, screen) = x11rb::connect(None)?;
        let visual = conn.setup().roots[screen]
            .allowed_depths
            .iter()
            .filter(|d| d.depth == 32)
            .flat_map(|d| &d.visuals)
            .find(|v| v.class == VisualClass::TRUE_COLOR && v.red_mask == 0x00FF_0000)
            .map(|v| v.visual_id)
            .ok_or("no visual with transparency")?;
        let manager = conn
            .intern_atom(false, format!("_NET_WM_CM_S{screen}").as_bytes())?
            .reply()?
            .atom;
        let composited = conn.get_selection_owner(manager)?.reply()?.owner != x11rb::NONE
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        Ok(Self {
            conn,
            screen,
            visual,
            composited,
        })
    }

    pub fn root(&self) -> Window {
        self.conn.setup().roots[self.screen].root
    }

    /// Everything asked so far is done. `false` when the server is gone.
    pub fn sync(&self) -> bool {
        self.conn.sync().is_ok()
    }

    /// Nothing is expected from the server, but its queue must not grow. `false` when it is gone.
    pub fn drain(&self) -> bool {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(_)) => {}
                Ok(None) => return self.conn.flush().is_ok(),
                Err(_) => return false,
            }
        }
    }

    /// The whole desktop and its main monitor.
    pub fn monitors(&self) -> Option<(VirtualScreen, VirtualScreen)> {
        let root = self.conn.get_geometry(self.root()).ok()?.reply().ok()?;
        let all = VirtualScreen {
            x: 0,
            y: 0,
            w: i32::from(root.width),
            h: i32::from(root.height),
        };
        let main = self
            .conn
            .randr_get_monitors(self.root(), true)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| {
                let found = r.monitors.iter().find(|m| m.primary);
                found.or(r.monitors.first()).map(|m| VirtualScreen {
                    x: i32::from(m.x),
                    y: i32::from(m.y),
                    w: i32::from(m.width),
                    h: i32::from(m.height),
                })
            });
        Some((all, main.unwrap_or(all)))
    }

    /// How much bigger than usual the user wants the text.
    fn scale(&self) -> f32 {
        let resources = self
            .conn
            .get_property(
                false,
                self.root(),
                AtomEnum::RESOURCE_MANAGER,
                AtomEnum::STRING,
                0,
                1 << 16,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default();
        resources
            .lines()
            .find_map(|l| l.strip_prefix("Xft.dpi:")?.trim().parse::<f32>().ok())
            .map_or(1.0, |dpi| (dpi / 96.0).clamp(1.0, 4.0))
    }
}

/// A click-through window with transparency that no window manager moves or decorates.
pub struct Surface {
    display: &'static Display,
    window: Window,
    gc: Gcontext,
    opacity: u32,
    picture: Vec<u8>,
    width: i32,
    height: i32,
    changed: bool,
    placed: Option<(i32, i32, u32)>,
}

impl Surface {
    pub fn new(class: &str, title: &str, width: i32, height: i32) -> Option<Self> {
        Self::open(display()?, class, title, width, height).ok()
    }

    fn open(
        display: &'static Display,
        class: &str,
        title: &str,
        width: i32,
        height: i32,
    ) -> Reply<Self> {
        let conn = &display.conn;
        let window = conn.generate_id()?;
        let gc = conn.generate_id()?;
        let colors = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colors, display.root(), display.visual)?;
        let aux = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .colormap(colors)
            .override_redirect(1)
            .backing_store(BackingStore::ALWAYS);
        conn.create_window(
            32,
            window,
            display.root(),
            0,
            0,
            u16::try_from(width)?,
            u16::try_from(height)?,
            0,
            WindowClass::INPUT_OUTPUT,
            display.visual,
            &aux,
        )?
        .check()?;
        conn.create_gc(gc, window, &CreateGCAux::new())?;
        let atom = |name: &str| -> Reply<u32> {
            Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
        };
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            format!("{class}\0TotalControllerAI\0").as_bytes(),
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atom("_NET_WM_WINDOW_TYPE")?,
            AtomEnum::ATOM,
            &[atom("_NET_WM_WINDOW_TYPE_NOTIFICATION")?],
        )?;
        // The mouse goes through: nowhere does the window take input.
        conn.shape_rectangles(
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[],
        )?
        .check()?;
        Ok(Self {
            display,
            window,
            gc,
            opacity: atom("_NET_WM_WINDOW_OPACITY")?,
            picture: vec![0; width as usize * height as usize * 4],
            width,
            height,
            changed: true,
            placed: None,
        })
    }

    fn put(&self) -> Reply<()> {
        self.display.conn.put_image(
            ImageFormat::Z_PIXMAP,
            self.window,
            self.gc,
            self.width as u16,
            self.height as u16,
            0,
            0,
            0,
            32,
            &self.picture,
        )?;
        Ok(())
    }

    fn try_present(&mut self, x: i32, y: i32, alpha: f32) -> Reply<()> {
        let conn = &self.display.conn;
        let opacity = (f64::from(alpha.clamp(0.0, 1.0)) * f64::from(u32::MAX)) as u32;
        let before = self.placed;
        if before.map(|p| p.2) != Some(opacity) {
            conn.change_property32(
                PropMode::REPLACE,
                self.window,
                self.opacity,
                AtomEnum::CARDINAL,
                &[opacity],
            )?;
        }
        if before.map(|p| (p.0, p.1)) != Some((x, y)) {
            let place = ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .stack_mode(StackMode::ABOVE);
            conn.configure_window(self.window, &place)?;
        }
        if !self.display.composited && self.changed {
            // Nobody blends it: only what is solid enough can be shown.
            let solid = solid_runs(&self.picture, self.width);
            conn.shape_rectangles(
                SO::SET,
                SK::BOUNDING,
                ClipOrdering::YX_BANDED,
                self.window,
                0,
                0,
                &solid,
            )?;
        }
        if before.is_none() {
            conn.map_window(self.window)?;
        }
        if self.changed || before.is_none() || !self.display.composited {
            self.put()?;
            self.changed = false;
        }
        self.placed = Some((x, y, opacity));
        self.display.conn.flush()?;
        Ok(())
    }
}

/// The parts of the picture that can be seen, row by row.
fn solid_runs(picture: &[u8], width: i32) -> Vec<Rectangle> {
    let mut runs = Vec::new();
    for (y, row) in picture.chunks_exact(width as usize * 4).enumerate() {
        let solid: Vec<bool> = row
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[3] >= SOLID)
            .collect();
        let mut x = 0;
        while x < solid.len() {
            let len = solid[x..].iter().take_while(|s| **s == solid[x]).count();
            if solid[x] {
                runs.push(Rectangle {
                    x: x as i16,
                    y: y as i16,
                    width: len as u16,
                    height: 1,
                });
            }
            x += len;
        }
    }
    runs
}

impl Canvas for Surface {
    fn size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    fn is_visible(&self) -> bool {
        self.placed.is_some()
    }

    fn pixels(&mut self) -> &mut [u8] {
        self.changed = true;
        &mut self.picture
    }

    fn present(&mut self, x: i32, y: i32, alpha: f32) {
        // A failure means that the screen is gone, and the loop sees that by itself.
        let _ = self.try_present(x, y, alpha);
    }

    fn hide(&mut self) {
        if self.placed.take().is_some() {
            let conn = &self.display.conn;
            // Emptied first: some desktops fade out a window that goes away.
            let _ = conn.clear_area(false, self.window, 0, 0, 0, 0);
            let _ = conn.unmap_window(self.window);
            let _ = conn.flush();
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        let _ = self.display.conn.free_gc(self.gc);
        let _ = self.display.conn.destroy_window(self.window);
        let _ = self.display.conn.flush();
    }
}

/// The fonts of the desktop, drawn by us.
pub struct Fonts {
    title: FontVec,
    detail: FontVec,
    scale: f32,
}

impl Fonts {
    /// Each font is a file and the number of the font in it.
    pub fn load(title: (&str, u32), detail: (&str, u32), scale: f32) -> Option<Self> {
        let open = |(file, index): (&str, u32)| {
            FontVec::try_from_vec_and_index(std::fs::read(file).ok()?, index).ok()
        };
        Some(Self {
            title: open(title)?,
            detail: open(detail)?,
            scale,
        })
    }

    fn of_the_desktop(scale: f32) -> Option<Self> {
        let title = matching_font("sans-serif:weight=180")?;
        let detail = matching_font("sans-serif")?;
        Self::load((&title.0, title.1), (&detail.0, detail.1), scale)
    }

    fn font(&self, line: Line) -> (&FontVec, PxScale) {
        let font = match line {
            Line::Title => &self.title,
            Line::Detail => &self.detail,
        };
        // The size of a text is that of its em square; the library wants the height of a line.
        let em = font.units_per_em().unwrap_or(1_000.0);
        let size = line.size() * self.scale * font.height_unscaled() / em;
        (font, PxScale::from(size))
    }

    /// Goes through the letters, giving where each one starts, and returns where the text ends.
    fn walk(&self, line: Line, text: &str, mut each: impl FnMut(ab_glyph::GlyphId, f32)) -> f32 {
        let (font, size) = self.font(line);
        let font = font.as_scaled(size);
        let (mut x, mut last) = (0.0, None);
        for c in text.chars() {
            let id = font.glyph_id(c);
            if id.0 == 0 {
                continue;
            }
            x += last.map_or(0.0, |l| font.kern(l, id));
            each(id, x);
            x += font.h_advance(id);
            last = Some(id);
        }
        x
    }

    pub fn measure(&self, line: Line, text: &str) -> f32 {
        self.walk(line, text, |_, _| {})
    }

    /// Writes in white over a BGRA picture.
    pub fn write(&self, picture: &mut [u8], width: i32, at: (i32, i32), line: Line, text: &str) {
        let (font, size) = self.font(line);
        let base = at.1 as f32 + font.as_scaled(size).ascent();
        let height = picture.len() as i32 / 4 / width.max(1);
        self.walk(line, text, |id, x| {
            let glyph = id.with_scale_and_position(size, point(at.0 as f32 + x, base));
            let Some(shape) = font.outline_glyph(glyph) else {
                return;
            };
            let corner = shape.px_bounds().min;
            shape.draw(|dx, dy, cover| {
                let (px, py) = (corner.x as i32 + dx as i32, corner.y as i32 + dy as i32);
                if (0..width).contains(&px) && (0..height).contains(&py) {
                    let at = ((py * width + px) * 4) as usize;
                    let ink = (cover.clamp(0.0, 1.0) * 255.0) as u8;
                    for channel in &mut picture[at..at + 3] {
                        *channel = (*channel).max(ink);
                    }
                }
            });
        });
    }
}

/// Asks the system which file has the font the user chose.
fn matching_font(pattern: &str) -> Option<(String, u32)> {
    let out = std::process::Command::new("fc-match")
        .args(["-f", "%{file}\n%{index}", pattern])
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let (file, index) = text.split_once('\n')?;
    // The high half names a variant of a variable font.
    let index = index.trim().parse::<u32>().unwrap_or(0) & 0xFFFF;
    Some((file.to_string(), index))
}

pub struct Text {
    surface: Surface,
    fonts: Fonts,
}

impl Text {
    /// `None` without fonts: the Orb goes without words.
    pub fn label() -> Option<Label<Self>> {
        let scale = display()?.scale();
        let (width, height) = label_size(scale);
        let text = Self {
            fonts: Fonts::of_the_desktop(scale)?,
            surface: Surface::new(
                "tca-orb-label",
                "TotalControllerAI Orb label",
                width,
                height,
            )?,
        };
        Some(Label::new(text, scale))
    }
}

impl TextCanvas for Text {
    type Canvas = Surface;

    fn canvas(&mut self) -> &mut Surface {
        &mut self.surface
    }

    fn measure(&mut self, line: Line, text: &str) -> f32 {
        self.fonts.measure(line, text)
    }

    fn write(&mut self, line: Line, x: i32, y: i32, text: &str) {
        let width = self.surface.width;
        let picture = self.surface.pixels();
        self.fonts.write(picture, width, (x, y), line, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_solid_parts_make_the_shape() {
        let mut picture = vec![0u8; 5 * 2 * 4];
        for x in [1, 2, 4] {
            picture[x * 4 + 3] = 255;
        }
        picture[5 * 4 + 3] = SOLID - 1;
        let runs: Vec<_> = solid_runs(&picture, 5)
            .iter()
            .map(|r| (r.x, r.y, r.width))
            .collect();
        assert_eq!(runs, [(1, 0, 2), (4, 0, 1)]);
    }
}
