//! Formula blocks use the same bounded background renderer as inline math.
//! Parsed nodes own the bitmap. No global cache retains a user's expressions.
use super::*;
use gpui_kit::component::text::{
    InlineElement, InlineRenderContext, MarkdownExtensions, MarkdownNode, MarkdownParseContext,
    MarkdownPlugin, markdown_ast,
};
use latex_rust::{Color, Dim, MathFont, MathStyle, ParseOptions, PngOptions};
use std::sync::{
    LazyLock, OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

const MAX_SOURCE_BYTES: usize = 1024;
const MAX_PIXELS: u32 = 512 * 1024;
const MAX_PENDING: usize = 8;
const EM: u32 = 36;
static PENDING: AtomicUsize = AtomicUsize::new(0);
static FONT: LazyLock<Option<MathFont>> = LazyLock::new(|| MathFont::stix_two_math().ok());

#[derive(Clone)]
struct Raster {
    image: MediaImage,
    baseline: u32,
}

fn rasterize(text: &str, block: bool, dark: bool) -> Option<Raster> {
    if text.is_empty() || text.len() > MAX_SOURCE_BYTES {
        return None;
    }
    let config = ParseOptions::new()
        .with_max_depth(20)
        .with_unicode_symbols(true);
    let (ast, _) = latex_rust::parse_with_options(text, &config).ok()?;
    let font = FONT.as_ref()?;
    let style = if block {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let tree = latex_rust::layout_with_max_depth(&ast, font, style, 24).ok()?;
    // Match render_png's ceil(em * dimension) before allocating a pixmap.
    let em = Dim::from_i64(i64::from(EM));
    let width = (&tree.width * &em).ceil_to_u32().ok()?;
    let height = ((&tree.height + &tree.depth) * &em).ceil_to_u32().ok()?;
    if width == 0
        || height == 0
        || width > 4096
        || height > 1024
        || width.checked_mul(height)? > MAX_PIXELS
    {
        return None;
    }
    let baseline = (&tree.height * &em).ceil_to_u32().ok()?.min(height);
    let options = PngOptions {
        color: if dark {
            Color::rgb(240, 238, 230)
        } else {
            Color::rgb(31, 30, 29)
        },
        dpi: Dim::from_i64(216),
        font_size_pt: Dim::from_i64(12),
        display: block,
        ..Default::default()
    };
    let bytes = latex_rust::render_png(&tree, font, &options).ok()?;
    Some(Raster {
        image: MediaImage::from_bytes(bytes)?,
        baseline,
    })
}

#[derive(Default)]
struct Slot {
    pending: AtomicBool,
    result: OnceLock<Option<Raster>>,
}

struct Formula {
    expression: String,
    light: Arc<Slot>,
    dark: Arc<Slot>,
}

struct Math {
    state: WeakEntity<TextViewState>,
    block: bool,
}

pub(super) fn extensions(state: WeakEntity<TextViewState>) -> MarkdownExtensions {
    MarkdownExtensions::default()
        .raw_html(false)
        .plugin(Math {
            state: state.clone(),
            block: true,
        })
        .plugin(Math {
            state,
            block: false,
        })
}

impl Math {
    fn image(&self, node: &MarkdownNode, cx: &mut App) -> Option<Raster> {
        let formula = node.data::<Formula>()?;
        let dark = gpui_kit::component::theme::Theme::global(cx).is_dark();
        let slot = if dark { &formula.dark } else { &formula.light };
        if let Some(result) = slot.result.get() {
            return result.clone();
        }
        if slot.pending.swap(true, Ordering::AcqRel) {
            return None;
        }
        if PENDING
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_PENDING).then_some(n + 1)
            })
            .is_err()
        {
            slot.pending.store(false, Ordering::Release);
            return None;
        }
        let expression = formula.expression.clone();
        let state = self.state.clone();
        let block = self.block;
        let slot = slot.clone();
        cx.spawn(async move |cx| {
            let rendered = cx
                .background_executor()
                .spawn(async move { rasterize(&expression, block, dark) })
                .await;
            PENDING.fetch_sub(1, Ordering::AcqRel);
            let _ = slot.result.set(rendered);
            let _ = state.update(cx, |state, cx| state.invalidate_inline_layout(cx));
        })
        .detach();
        None
    }
}

impl MarkdownPlugin for Math {
    fn is_block(&self) -> bool {
        self.block
    }
    fn name(&self) -> &str {
        if self.block {
            "display-math"
        } else {
            "inline-math"
        }
    }

    fn parse(
        &self,
        node: &markdown_ast::Node,
        cx: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let source = cx.node_source(node)?;
        let expression = match node {
            markdown_ast::Node::Math(n) if self.block => {
                // Do not rasterize incomplete display fences during streaming.
                if source.trim().len() < 5 || !source.trim_end().ends_with("$$") {
                    return None;
                }
                &n.value
            }
            markdown_ast::Node::InlineMath(n) if !self.block => {
                if n.value.starts_with(char::is_whitespace)
                    || n.value.ends_with(char::is_whitespace)
                {
                    return None;
                }
                &n.value
            }
            _ => return None,
        };
        if expression.is_empty() || expression.len() > MAX_SOURCE_BYTES {
            return None;
        }
        let value = Formula {
            expression: expression.clone(),
            light: Default::default(),
            dark: Default::default(),
        };
        Some(
            MarkdownNode::new(self.name(), value)
                .markdown(source.to_owned())
                .text(source.to_owned())
                .accessibility_label(expression.clone()),
        )
    }

    fn render(&self, node: &MarkdownNode, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let source = node
            .data::<Formula>()
            .map_or(node.as_text(), |f| f.expression.as_str());
        let mut row = div().w_full().flex().flex_col().py(px(6.0)).gap(px(5.0));
        if let Some(raster) = self.image(node, cx) {
            let (w, h) = raster.image.dimensions();
            row = row.child(
                div().id("math-content").overflow_x_scroll().child(
                    img(raster.image.gpui)
                        .w(px(w as f32 / 2.0))
                        .h(px(h as f32 / 2.0))
                        .flex_none(),
                ),
            );
        } else {
            row = row.child(div().font(theme::mono()).child(source.to_owned()));
        }
        row.child(div().text_size(px(12.0)).child(delivery::copy_button(
            "复制 LaTeX",
            source.to_owned().into(),
        )))
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        context: &InlineRenderContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Option<InlineElement> {
        let raster = self.image(node, cx)?;
        let scale = f32::from(context.font_size()) / EM as f32;
        let (w, h) = raster.image.dimensions();
        if w as f32 * scale > 360.0 || h as f32 * scale > 96.0 {
            return None;
        }
        Some(
            InlineElement::new(
                img(raster.image.gpui)
                    .w(px(w as f32 * scale))
                    .h(px(h as f32 * scale)),
            )
            .with_baseline(px(raster.baseline as f32 * scale)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formula_renders_locally_and_rejects_excessive_input() {
        let image = rasterize(r"\frac{1}{2}+\sqrt{x^2}", true, false).unwrap();
        let (w, h) = image.image.dimensions();
        assert!(w * h <= MAX_PIXELS && image.baseline <= h);
        assert!(rasterize(&"z".repeat(MAX_SOURCE_BYTES + 1), false, false).is_none());
        assert!(
            rasterize(
                &format!("{}x{}", "{".repeat(30), "}".repeat(30)),
                true,
                true
            )
            .is_none()
        );
        assert!(rasterize(&"x".repeat(1000), true, true).is_none());
    }
}
