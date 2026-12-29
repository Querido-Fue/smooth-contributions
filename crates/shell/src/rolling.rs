//! A pair of small composition surfaces for each place in a changing number.
//! The page still owns the units, punctuation, tooltips and hit rectangles.
use crate::surface::Cx;
use crate::ui::Ui;
use smooth_compose::{Align, Layer, TextStyle};
use smooth_core::{rect, Rect};
use std::collections::HashMap;
use windows::core::Result;
use windows::UI::Composition::ContainerVisual;
use windows_numerics::{Vector2, Vector3};

type Key = (String, i32);

#[derive(Clone)]
pub struct Digit {
    key: Key,
    glyph: char,
    value: f64,
    r: Rect,
    style: TextStyle,
}

// Align from the decimal separator. In 9.9 -> 10.0 the units keep their identity.
// A clock has the same rule with all the separators left in place.
fn places(text: &str) -> impl Iterator<Item = i32> {
    let whole = text.split(['.', ',']).next().unwrap_or(text);
    let units = whole.bytes().filter(u8::is_ascii_digit).count() as i32 - 1;
    (0..).map(move |i| units - i)
}

impl Ui<'_, '_> {
    pub fn number(&mut self, field: &str, text: &str, r: Rect, style: TextStyle) {
        if !self.roll || field.is_empty() || !text.bytes().any(|b| b.is_ascii_digit()) {
            return self.p.text(text, r, style);
        }
        let cells = self.p.number(text, r, style);
        let value = text.chars().filter(|c| c.is_ascii_digit() || matches!(c, '-' | '.' | ',')).collect::<String>().replace(',', ".").parse().unwrap_or(0.);
        for ((glyph, r), place) in cells.into_iter().zip(places(text)) {
            self.out.digits.push(Digit { key: (field.into(), place), value, glyph, r, style });
        }
    }
}

struct Wheel {
    clip: ContainerVisual,
    face: Layer,
    back: Option<Layer>,
    glyph: char,
    value: f64,
    style: TextStyle,
    size: (f32, f32, f32),
}

#[derive(Default)]
pub struct Wheels(HashMap<Key, Wheel>);

impl Wheels {
    pub fn sync(&mut self, cx: &Cx, host: &ContainerVisual, items: &[Digit]) -> Result<()> {
        if items.is_empty() && self.0.is_empty() {
            return Ok(());
        }
        let k = cx.scale;
        let kids = host.Children()?;
        let mut old = std::mem::take(&mut self.0);
        let (mut field, mut row, mut index) = (None, 0, 0);
        for d in items {
            if self.0.contains_key(&d.key) {
                continue;
            }
            let width = (d.r.w * k).ceil() + 2.;
            let height = (d.r.h * k).round().max(1.);
            let size = (width, height, k);
            let previous = old.remove(&d.key);
            let mut w = match previous {
                Some(w) if w.size == size && !w.face.stale() => w,
                other => {
                    if let Some(w) = other {
                        kids.Remove(&w.clip)?;
                    }
                    let clip = cx.gfx.compositor.CreateContainerVisual()?;
                    clip.SetClip(&cx.gfx.compositor.CreateInsetClip()?)?;
                    clip.SetSize(Vector2 { X: width, Y: height })?;
                    let face = cx.gfx.layer()?;
                    clip.Children()?.InsertAtTop(&face.visual)?;
                    kids.InsertAtTop(&clip)?;
                    Wheel { clip, face, back: None, glyph: d.glyph, value: d.value, style: d.style, size }
                }
            };
            w.clip.SetOffset(Vector3 { X: (d.r.cx() * k - width / 2.).round(), Y: (d.r.cy() * k - height / 2.).round(), Z: 0. })?;
            let changed = w.glyph != d.glyph;
            if changed {
                if w.back.is_none() {
                    let back = cx.gfx.layer()?;
                    w.clip.Children()?.InsertAtTop(&back.visual)?;
                    w.back = Some(back);
                }
                std::mem::swap(&mut w.face, w.back.as_mut().unwrap());
            }
            if changed || w.face.stale() || w.style != d.style {
                w.face.paint((width - 0.01) / k, (height - 0.01) / k, k, |p| {
                    p.verbatim(|| p.text(&d.glyph.to_string(), rect(-1., 0., width / k + 2., height / k), TextStyle { align: Align::Center, ..d.style }));
                })?;
            }
            if changed {
                if field != Some(&d.key.0) {
                    row += usize::from(field.is_some());
                    field = Some(&d.key.0);
                    index = 0;
                }
                let timing = cx.motion.digit(index);
                let delay = timing.delay + cx.motion.next_number(row);
                let travel = if d.value >= w.value || d.key.0.starts_with("clock") { height } else { -height };
                let blur = (d.style.size * 0.069).clamp(0.72, 1.36) * k;
                w.face.roll_digit(travel, true, timing.duration, delay, blur)?;
                w.back.as_ref().unwrap().roll_digit(travel, false, timing.duration, delay, blur)?;
                index += 1;
            }
            (w.glyph, w.value, w.style) = (d.glyph, d.value, d.style);
            self.0.insert(d.key.clone(), w);
        }
        for w in old.into_values() {
            kids.Remove(&w.clip)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_digits_survive_changes_in_precision_or_length() {
        let slots = |s: &str| s.bytes().filter(u8::is_ascii_digit).zip(places(s)).map(|(_, i)| i).collect::<Vec<_>>();
        assert_eq!(slots("9,9 MB/s"), [0, -1]);
        assert_eq!(slots("10.0 MB/s"), [1, 0, -1]);
        assert_eq!(slots("%100"), [2, 1, 0]);
        assert_eq!(slots("9:59:59 AM"), [4, 3, 2, 1, 0]);
    }
}
