//! A selection is a pair of display-cell positions in the wrapped transcript,
//! not terminal screen coordinates. Scrolling therefore retains offscreen text.
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub type Point = (usize, usize);
#[derive(Default)]
pub struct Selection {
    pub anchor: Option<Point>,
    pub end: Option<Point>,
    pub dragging: bool,
}
impl Selection {
    pub fn range(&self) -> Option<(Point, Point)> {
        let a = self.anchor?;
        let b = self.end?;
        (a != b).then_some((a.min(b), a.max(b)))
    }
    pub fn copy(&self, row_at: impl Fn(usize) -> Option<String>) -> Option<String> {
        let ((first, start), (last, end)) = self.range()?;
        let mut out = vec![];
        for i in first..=last {
            let row = row_at(i)?;
            let lo = if i == first { start } else { 0 };
            let hi = if i == last { end + 1 } else { usize::MAX };
            let mut col = 0;
            let mut text = String::new();
            for g in row.graphemes(true) {
                let next = col + g.width();
                if next > lo && col < hi {
                    text.push_str(g);
                }
                col = next;
            }
            out.push(text.trim_end().to_owned());
        }
        Some(out.join("\n").trim_matches('\n').to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reverse_and_wide_selection() {
        let rows = ["before 中文", "offscreen", "last end"];
        let s = Selection {
            anchor: Some((2, 3)),
            end: Some((0, 7)),
            dragging: false,
        };
        assert_eq!(
            s.copy(|i| Some(rows[i].into())).unwrap(),
            "中文\noffscreen\nlast"
        );
    }
}
