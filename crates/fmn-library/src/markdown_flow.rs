//! Measured inline boxes for Markdown. Text and Tex still own all shaping and
//! formula layout; this module only seats their immutable results on baselines.
use crate::vmobject::VMobject;

pub(super) struct InlineBox {
    pub geometry: VMobject,
    pub advance: f64,
    pub height: f64,
    pub depth: f64,
    pub space: bool,
    pub hard_break: bool,
}

impl InlineBox {
    pub(super) fn line_break() -> Self {
        Self {
            geometry: VMobject::new(),
            advance: 0.0,
            height: 0.0,
            depth: 0.0,
            space: false,
            hard_break: true,
        }
    }
}

type MeasuredLine = (Vec<(VMobject, f64)>, f64, f64);

pub(super) fn flow(boxes: Vec<InlineBox>, width: Option<f64>, leading: f64) -> VMobject {
    let mut lines: Vec<MeasuredLine> = Vec::new();
    let (mut line, mut x, mut height, mut depth) = (Vec::new(), 0.0, leading * 0.8, leading * 0.2);
    let mut pending_space = 0.0;
    let mut items = boxes.into_iter();
    while let Some(item) = items.next() {
        if item.hard_break {
            lines.push((std::mem::take(&mut line), height, depth));
            (x, height, depth, pending_space) = (0.0, leading * 0.8, leading * 0.2, 0.0);
            continue;
        }
        if item.space {
            if !line.is_empty() {
                pending_space += item.advance;
            }
            continue;
        }
        // Adjacent runs can be pieces of one word, including a style
        // change or a formula followed by punctuation. Decide the wrap at
        // its preceding space using the complete advance, then emit the
        // original boxes in order so each remains independently animatable.
        let mut following = 0;
        let mut advance = item.advance;
        for next in items.as_slice() {
            if next.space || next.hard_break {
                break;
            }
            following += 1;
            advance += next.advance;
        }
        if !line.is_empty() && width.is_some_and(|w| x + pending_space + advance > w) {
            lines.push((std::mem::take(&mut line), height, depth));
            (x, height, depth, pending_space) = (0.0, leading * 0.8, leading * 0.2, 0.0);
        }
        x += pending_space;
        pending_space = 0.0;
        for piece in std::iter::once(item).chain(items.by_ref().take(following)) {
            line.push((piece.geometry, x));
            x += piece.advance;
            height = height.max(piece.height);
            depth = depth.max(piece.depth);
        }
    }
    if !line.is_empty() {
        lines.push((line, height, depth));
    }
    let mut children = Vec::new();
    let mut top = 0.0;
    for (line, height, depth) in lines {
        let baseline = top - height;
        children.extend(
            line.into_iter()
                .map(|(geometry, x)| geometry.shifted([x, baseline, 0.0])),
        );
        top = baseline - depth - leading * 0.2;
    }
    VMobject::new().with_children(children)
}
