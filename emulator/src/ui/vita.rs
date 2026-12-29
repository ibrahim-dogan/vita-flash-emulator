//! A drawing of the console with one of its controls marked, so that a setting
//! shows which button it's about.

use super::{Color, Gfx, Icon, Pattern, Rect, card_with, theme};
use crate::input::Btn;

/// A control of the console.
#[derive(Clone, Copy, PartialEq)]
pub enum Part {
    Button(Btn),
    LeftStick,
    RightStick,
}

/// Width by height of the drawing.
pub const ASPECT: f32 = 2.2;

/// Draws the console `w` wide with its top left at (`x`, `y`), `marked` in the
/// colour of a selection.
pub fn draw(g: &mut Gfx, x: f32, y: f32, w: f32, marked: Option<Part>) {
    let u = w / 100.0;
    let h = w / ASPECT;
    let at = |cx: f32, cy: f32| (x + cx * u, y + cy * u);
    let fill = |part: Part, usual: Color| if marked == Some(part) { theme::SUN } else { usual };

    // Shoulder buttons, behind the body.
    for (b, bx) in [(Btn::L, 7.0), (Btn::R, 75.0)] {
        let r = Rect::new(x + bx * u, y - 2.4 * u, 18.0 * u, 12.0 * u);
        g.rounded_outline(r, 5.0 * u, theme::BORDER, theme::INK, fill(Part::Button(b), theme::PAPER_DIM));
    }
    let body = Rect::new(x, y, w, h);
    card_with(g, body, h * 0.46, theme::PAPER, theme::BORDER, 4.0);

    // The screen, with a game on it.
    let screen = Rect::new(x + 22.0 * u, y + 5.5 * u, 56.0 * u, h - 11.0 * u);
    g.rounded(screen, 3.0 * u, theme::INK);
    let picture = screen.inset(1.4 * u);
    g.push_clip(picture);
    g.rect(picture, theme::BLUE);
    g.pattern(Pattern::Dots, picture, theme::PAPER.alpha(0.18));
    g.pop_clip();
    let logo = 15.0 * u;
    super::logo(g, Rect::new(picture.center_x() - logo * 0.5, picture.center_y() - logo * 0.5, logo, logo));

    // D-pad: a plus whose arms can be marked.
    let (cx, cy) = at(11.5, 16.0);
    let (arm, thick) = (6.6 * u, 4.6 * u);
    g.rounded(Rect::new(cx - arm, cy - thick * 0.5, arm * 2.0, thick), 1.4 * u, theme::INK);
    g.rounded(Rect::new(cx - thick * 0.5, cy - arm, thick, arm * 2.0), 1.4 * u, theme::INK);
    for (b, dx, dy) in [(Btn::Up, 0.0, -1.0), (Btn::Down, 0.0, 1.0), (Btn::Left, -1.0, 0.0), (Btn::Right, 1.0, 0.0)] {
        if marked == Some(Part::Button(b)) {
            let (mx, my, s) = (cx + dx * arm * 0.72, cy + dy * arm * 0.72, thick * 1.25);
            g.rounded(Rect::new(mx - s * 0.5, my - s * 0.5, s, s), 1.4 * u, theme::INK);
            g.rounded(Rect::new(mx - s * 0.5, my - s * 0.5, s, s).inset(1.0 * u), 1.0 * u, theme::SUN);
        }
    }

    // Face buttons.
    let (cx, cy) = at(88.5, 16.0);
    for (b, icon, color, dx, dy) in [
        (Btn::Triangle, Icon::Triangle, theme::TRIANGLE, 0.0, -1.0),
        (Btn::Circle, Icon::CircleBtn, theme::CIRCLE, 1.0, 0.0),
        (Btn::Cross, Icon::Cross, theme::CROSS, 0.0, 1.0),
        (Btn::Square, Icon::Square, theme::SQUARE, -1.0, 0.0),
    ] {
        let on = marked == Some(Part::Button(b));
        let (bx, by) = (cx + dx * 5.3 * u, cy + dy * 5.3 * u);
        let radius = if on { 3.9 * u } else { 3.0 * u };
        g.circle(bx, by, radius, theme::INK);
        if on {
            g.circle(bx, by, radius - 1.0 * u, theme::SUN);
        }
        let s = 5.6 * u;
        g.icon(icon, bx - s * 0.5, by - s * 0.5, s, if on { theme::ON_ACCENT } else { color });
    }

    // Sticks, and the two small buttons under the right one.
    for (part, sx) in [(Part::LeftStick, 13.5), (Part::RightStick, 86.5)] {
        let (cx, cy) = at(sx, 30.0);
        g.circle(cx, cy, 4.2 * u, theme::INK);
        g.circle(cx, cy, 2.8 * u, fill(part, theme::FAINT));
    }
    for (b, sx) in [(Btn::Select, 82.0), (Btn::Start, 88.0)] {
        let (cx, cy) = at(sx, 38.4);
        let on = marked == Some(Part::Button(b));
        let r = Rect::new(cx - 2.2 * u, cy - 1.3 * u, 4.4 * u, 2.6 * u);
        g.rounded(if on { r.inset(-1.0 * u) } else { r }, 1.3 * u, theme::INK);
        if on {
            g.rounded(r, 1.3 * u, theme::SUN);
        }
    }
}
