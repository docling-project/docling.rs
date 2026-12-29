//! OpenDocument drawings to SVG pictures (#1382, `render_drawings`).
//!
//! A flowchart or a diagram an author draws in LibreOffice is a set of
//! shapes: `draw:custom-shape` (its `draw:enhanced-geometry/@draw:type`
//! names the figure: `rectangle`, `diamond`, `flowchart-process`, …),
//! `draw:rect`, `draw:ellipse` / `draw:circle`, `draw:line`, grouped in a
//! `draw:g` or joined by `draw:connector`s (`draw:start-shape` /
//! `draw:end-shape` name the shapes they join). docling reads such shapes as
//! their texts alone. Here each one is written as the DrawingML shape of the
//! same geometry — most of LibreOffice's types are DrawingML presets under
//! another name — with its graphic style's fill, outline and arrow ends, and
//! the drawing is drawn by `docx_drawingml` as a Word or a slide drawing is
//! (#858): one SVG picture, and the flowchart `extract_diagrams` reads when
//! the connectors name the shapes they join.
//!
//! Positions are the shapes' `svg:x` / `svg:y` (a line's or a connector's
//! `svg:x1` … `svg:y2`), or the translation of a `draw:transform`; a
//! rotation is not drawn. A type without a preset of the same shape is drawn
//! as its box, with a `DOCLING_RS_DEBUG` diagnostic.

use std::collections::HashMap;
use std::fmt::Write as _;

use docling_core::PictureImage;
use roxmltree::{Document, Node as XmlNode};

use super::docx_drawingml::{self, SmartArt, Theme};

/// English Metric Units per centimetre, inch and point.
const EMU_PER_CM: f64 = 360_000.0;
const EMU_PER_INCH: f64 = 914_400.0;
const EMU_PER_PT: f64 = 12_700.0;

/// LibreOffice's default shape fill and outline (its default graphic
/// style), for a document whose styles name none.
const DEFAULT_FILL: &str = "729FCF";
const DEFAULT_STROKE: &str = "3465A4";

/// What drawing an OpenDocument file's shapes needs: the graphic styles
/// they resolve their fill and outline through, the text size of a label,
/// and the diagram format.
pub(super) struct OdfDrawings {
    styles: GraphicStyles,
    theme: Theme,
    diagrams: crate::DiagramFormat,
}

/// A drawing drawn: its SVG picture, and its flowchart as a code item's
/// `(language, text)` when its connectors tell it.
pub(super) struct Drawn {
    pub(super) image: PictureImage,
    pub(super) diagram: Option<(String, String)>,
}

impl OdfDrawings {
    /// The drawing context of a document: its graphic styles (automatic
    /// ones in `content.xml`, named ones and the default in `styles.xml`,
    /// or both in one flat document), and LibreOffice's default label size
    /// — 18 pt in a presentation, 12 pt elsewhere.
    pub(super) fn read(
        content: &Document,
        styles: Option<&Document>,
        presentation: bool,
        diagrams: crate::DiagramFormat,
    ) -> Self {
        OdfDrawings {
            styles: GraphicStyles::read(content, styles),
            theme: Theme::default().with_default_size(if presentation { 18.0 } else { 12.0 }),
            diagrams,
        }
    }

    /// The drawings under `container` — a slide, a paragraph, a sheet, the
    /// body of a text document — in document order: each outermost group
    /// (`draw:g`) holding a shape, and each set of shapes outside a group
    /// that connectors join (two shapes or more), keyed by its first node
    /// in document order. `deep` looks below the container's children (a
    /// paragraph's or a sheet's shapes sit in spans and cells); a slide's
    /// are its children.
    pub(super) fn find<'a, 'i>(
        container: XmlNode<'a, 'i>,
        deep: bool,
    ) -> Vec<Vec<XmlNode<'a, 'i>>> {
        let candidates: Vec<XmlNode<'a, 'i>> = if deep {
            // Not inside a group (the outermost one is the drawing) nor
            // inside a text box (its blocks walk on their own, #831).
            container
                .descendants()
                .skip(1)
                .filter(|n| {
                    !n.ancestors()
                        .skip(1)
                        .take_while(|a| *a != container)
                        .any(|a| a.has_tag_name("g") || super::odf::is_text_box(a))
                })
                .collect()
        } else {
            container.children().collect()
        };
        let mut found: Vec<Vec<XmlNode<'a, 'i>>> = Vec::new();
        let mut loose: Vec<XmlNode<'a, 'i>> = Vec::new();
        for n in candidates.into_iter().filter(XmlNode::is_element) {
            if is_group(n) {
                if n.descendants().any(is_shape) {
                    found.push(vec![n]);
                }
            } else if is_shape(n) || is_connector(n) {
                loose.push(n);
            }
        }
        found.extend(joined(&loose));
        found.sort_by_key(|set| set[0].range().start);
        found
    }

    /// The drawing `el` starts among its parent's children — the group it
    /// is, or the set of joined shapes whose first node it is — if any.
    pub(super) fn starting_at<'a, 'i>(el: XmlNode<'a, 'i>) -> Option<Vec<XmlNode<'a, 'i>>> {
        if !(is_group(el) || is_shape(el) || is_connector(el)) {
            return None;
        }
        let parent = el.parent_element()?;
        Self::find(parent, false)
            .into_iter()
            .find(|set| set[0] == el)
    }

    /// One drawing — a group, or shapes and their connectors — drawn.
    pub(super) fn draw(&self, drawing: &[XmlNode]) -> Option<Drawn> {
        let shapes: Vec<XmlNode> = drawing
            .iter()
            .flat_map(|n| {
                if is_group(*n) {
                    n.descendants()
                        .filter(|d| is_shape(*d) || is_connector(*d))
                        .collect::<Vec<_>>()
                } else {
                    vec![*n]
                }
            })
            .collect();
        let xml = self.drawingml(&shapes);
        let dom = Document::parse(&xml).ok()?;
        let nodes: Vec<XmlNode> = dom
            .root_element()
            .children()
            .filter(XmlNode::is_element)
            .collect();
        let rendered = docx_drawingml::render_shapes(&nodes, &self.theme, &SmartArt::new())?;
        let diagram = docx_drawingml::diagram(&rendered, self.diagrams);
        Some(Drawn {
            image: rendered.image,
            diagram,
        })
    }

    /// The shapes as PresentationML shapes (`p:sp`, `p:cxnSp`) in EMU, in
    /// one `p:spTree` — what `docx_drawingml` draws.
    fn drawingml(&self, shapes: &[XmlNode]) -> String {
        // A connector names the shapes it joins by `draw:id` (or `xml:id`);
        // the DrawingML shapes are numbered from 2 in document order.
        let number = |id: &str| {
            shapes
                .iter()
                .position(|s| shape_id(*s) == Some(id))
                .map(|i| i + 2)
        };
        let mut out = String::from(r#"<p:spTree xmlns:p="p" xmlns:a="a">"#);
        for (index, shape) in shapes.iter().enumerate() {
            let Some([x0, y0, x1, y1]) = bounds(*shape) else {
                continue;
            };
            let style = attr(*shape, "style-name");
            let property = |name: &str| self.styles.get(style, name);
            let kind = preset(*shape);
            let line = is_connector(*shape) || shape.has_tag_name("line");
            let tag = if is_connector(*shape) { "cxnSp" } else { "sp" };
            let name = escape(attr(*shape, "name").unwrap_or_default());
            let _ = write!(out, "<p:{tag}>");
            if is_connector(*shape) {
                let _ = write!(
                    out,
                    r#"<p:nvCxnSpPr><p:cNvPr id="{}" name="{name}"/><p:cNvCxnSpPr>"#,
                    index + 2
                );
                for (end, site) in [("start-shape", "stCxn"), ("end-shape", "endCxn")] {
                    if let Some(n) = attr(*shape, end).and_then(number) {
                        let _ = write!(out, r#"<a:{site} id="{n}" idx="0"/>"#);
                    }
                }
                out.push_str("</p:cNvCxnSpPr></p:nvCxnSpPr>");
            } else {
                let _ = write!(
                    out,
                    r#"<p:nvSpPr><p:cNvPr id="{}" name="{name}"/></p:nvSpPr>"#,
                    index + 2
                );
            }
            // A line runs from its first end to its second: flipped when it
            // goes left or up.
            let at = |name: &str| attr(*shape, name).and_then(length);
            let flip_h = line && at("x2") < at("x1");
            let flip_v = line && at("y2") < at("y1");
            let _ = write!(
                out,
                r#"<p:spPr><a:xfrm{}{}><a:off x="{x0}" y="{y0}"/><a:ext cx="{}" cy="{}"/></a:xfrm><a:prstGeom prst="{kind}"><a:avLst/></a:prstGeom>"#,
                if flip_h { r#" flipH="1""# } else { "" },
                if flip_v { r#" flipV="1""# } else { "" },
                x1 - x0,
                y1 - y0
            );
            let fill = property("fill").unwrap_or("solid");
            if line || fill == "none" {
                out.push_str("<a:noFill/>");
            } else {
                let colour =
                    property("fill-color").map_or(DEFAULT_FILL, |c| c.trim_start_matches('#'));
                let _ = write!(
                    out,
                    r#"<a:solidFill><a:srgbClr val="{}"/></a:solidFill>"#,
                    escape(colour)
                );
            }
            if property("stroke") == Some("none") {
                out.push_str("<a:ln><a:noFill/></a:ln>");
            } else {
                let colour =
                    property("stroke-color").map_or(DEFAULT_STROKE, |c| c.trim_start_matches('#'));
                // A hairline (`0cm`) is drawn one pixel wide.
                let width = property("stroke-width")
                    .and_then(length)
                    .unwrap_or(0)
                    .max(9525);
                let _ = write!(
                    out,
                    r#"<a:ln w="{width}"><a:solidFill><a:srgbClr val="{}"/></a:solidFill>"#,
                    escape(colour)
                );
                if property("stroke-dash").is_some() && property("stroke") == Some("dash") {
                    out.push_str(r#"<a:prstDash val="dash"/>"#);
                }
                if property("marker-start").is_some_and(|m| !m.is_empty()) {
                    out.push_str(r#"<a:headEnd type="triangle"/>"#);
                }
                if property("marker-end").is_some_and(|m| !m.is_empty()) {
                    out.push_str(r#"<a:tailEnd type="triangle"/>"#);
                }
                out.push_str("</a:ln>");
            }
            out.push_str("</p:spPr>");
            let paragraphs: Vec<String> = shape
                .children()
                .filter(|c| c.has_tag_name("p") || c.has_tag_name("h"))
                .map(|p| {
                    p.descendants()
                        .filter(|n| n.is_text())
                        .filter_map(|n| n.text())
                        .collect::<String>()
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|t| !t.is_empty())
                .collect();
            if !paragraphs.is_empty() {
                out.push_str(r#"<p:txBody><a:bodyPr anchor="ctr"/>"#);
                for text in &paragraphs {
                    let _ = write!(
                        out,
                        r#"<a:p><a:pPr algn="ctr"/><a:r><a:t>{}</a:t></a:r></a:p>"#,
                        escape(text)
                    );
                }
                out.push_str("</p:txBody>");
            }
            let _ = write!(out, "</p:{tag}>");
        }
        out.push_str("</p:spTree>");
        out
    }
}

/// The shapes a drawing is made of (connectors aside).
const SHAPES: [&str; 5] = ["custom-shape", "rect", "ellipse", "circle", "line"];

/// The OpenDocument drawing namespace (and OpenOffice 1.x's, whose element
/// names are the same).
fn is_drawing_ns(n: XmlNode) -> bool {
    n.tag_name()
        .namespace()
        .is_some_and(|ns| ns.contains(":drawing:") || ns.ends_with("/drawing"))
}

fn is_group(n: XmlNode) -> bool {
    n.is_element() && n.tag_name().name() == "g" && is_drawing_ns(n)
}

pub(super) fn is_shape(n: XmlNode) -> bool {
    n.is_element() && SHAPES.contains(&n.tag_name().name()) && is_drawing_ns(n)
}

/// An element of a drawing: a shape or a group of them.
pub(super) fn is_drawing(n: XmlNode) -> bool {
    is_group(n) || holds_text(n)
}

/// A shape that can hold paragraphs of its own (#1515) — ODF's
/// `draw:shape` elements, the connector's label and the callout included.
pub(super) fn holds_text(n: XmlNode) -> bool {
    is_shape(n)
        || is_connector(n)
        || n.is_element()
            && matches!(
                n.tag_name().name(),
                "polyline" | "polygon" | "regular-polygon" | "path" | "caption" | "measure"
            )
            && is_drawing_ns(n)
}

pub(super) fn is_connector(n: XmlNode) -> bool {
    n.is_element() && n.tag_name().name() == "connector" && is_drawing_ns(n)
}

/// An attribute by its local name.
fn attr<'a>(n: XmlNode<'a, '_>, name: &str) -> Option<&'a str> {
    n.attributes().find(|a| a.name() == name).map(|a| a.value())
}

/// A shape's id as connectors name it: `draw:id`, else `xml:id`.
fn shape_id<'a>(n: XmlNode<'a, '_>) -> Option<&'a str> {
    attr(n, "id")
}

/// Shapes that connectors join, each set with its connectors, in document
/// order; only sets of two shapes or more.
fn joined<'a, 'i>(items: &[XmlNode<'a, 'i>]) -> Vec<Vec<XmlNode<'a, 'i>>> {
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let mut parent: Vec<usize> = (0..items.len()).collect();
    for (i, connector) in items.iter().enumerate().filter(|(_, n)| is_connector(**n)) {
        for end in ["start-shape", "end-shape"] {
            let Some(id) = attr(*connector, end) else {
                continue;
            };
            if let Some(j) = items
                .iter()
                .position(|n| is_shape(*n) && shape_id(*n) == Some(id))
            {
                let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                parent[b] = a;
            }
        }
    }
    let mut sets: Vec<(usize, Vec<XmlNode<'a, 'i>>)> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let r = root(&mut parent, i);
        match sets.iter_mut().find(|(root, _)| *root == r) {
            Some((_, set)) => set.push(*item),
            None => sets.push((r, vec![*item])),
        }
    }
    sets.into_iter()
        .map(|(_, set)| set)
        .filter(|set| set.iter().filter(|n| is_shape(**n)).count() >= 2)
        .collect()
}

/// A length (`2.5cm`, `10mm`, `1in`, `12pt`, `1pc`, `96px`) in EMU.
fn length(value: &str) -> Option<i64> {
    let value = value.trim();
    let split = value
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let number: f64 = number.trim().parse().ok()?;
    let factor = match unit {
        "cm" => EMU_PER_CM,
        "mm" => EMU_PER_CM / 10.0,
        "in" | "inch" => EMU_PER_INCH,
        "pt" => EMU_PER_PT,
        "pc" => EMU_PER_PT * 12.0,
        "px" => EMU_PER_INCH / 96.0,
        _ => return None,
    };
    let emu = (number * factor).round();
    emu.is_finite().then_some(emu as i64)
}

/// The translation of a `draw:transform` (`rotate (…) translate (x y)`),
/// where LibreOffice places a rotated shape instead of `svg:x` / `svg:y`.
fn translation(transform: &str) -> Option<(i64, i64)> {
    let rest = &transform[transform.find("translate")? + "translate".len()..];
    let inner = rest.trim_start().strip_prefix('(')?;
    let inner = &inner[..inner.find(')')?];
    let mut parts = inner.split_whitespace();
    Some((length(parts.next()?)?, length(parts.next()?)?))
}

/// A shape's box, `[left, top, right, bottom]` EMU: a line's or a
/// connector's from its two ends, any other shape's from its position and
/// size.
fn bounds(n: XmlNode) -> Option<[i64; 4]> {
    let at = |name: &str| attr(n, name).and_then(length);
    if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (at("x1"), at("y1"), at("x2"), at("y2")) {
        return Some([x1.min(x2), y1.min(y2), x1.max(x2), y1.max(y2)]);
    }
    let (x, y) = match (at("x"), at("y")) {
        (Some(x), Some(y)) => (x, y),
        _ => translation(attr(n, "transform")?)?,
    };
    Some([x, y, x + at("width")?, y + at("height")?])
}

/// A shape's geometry as the DrawingML preset of the same figure.
fn preset(n: XmlNode) -> &'static str {
    match n.tag_name().name() {
        "ellipse" | "circle" => "ellipse",
        "line" => "line",
        "connector" => match attr(n, "type") {
            Some("standard") => "bentConnector3",
            Some("curve") => "curvedConnector3",
            _ => "straightConnector1",
        },
        "custom-shape" => n
            .children()
            .find(|c| c.has_tag_name("enhanced-geometry"))
            .and_then(|g| attr(g, "type"))
            .map_or("rect", custom_shape_preset),
        _ => "rect",
    }
}

/// LibreOffice's custom shape types (`draw:enhanced-geometry/@draw:type`)
/// and the DrawingML presets of the same figure. LibreOffice writes a
/// shape imported from Office as `ooxml-<preset>`; another type is drawn as
/// its box.
fn custom_shape_preset(kind: &str) -> &'static str {
    match kind.strip_prefix("ooxml-").unwrap_or(kind) {
        "rectangle" | "rect" | "square" => "rect",
        "round-rectangle" | "round-square" | "roundRect" => "roundRect",
        "ellipse" | "circle" => "ellipse",
        "diamond" => "diamond",
        "isosceles-triangle" | "triangle" => "triangle",
        "right-triangle" | "rtTriangle" => "rtTriangle",
        "parallelogram" => "parallelogram",
        "trapezoid" => "trapezoid",
        "hexagon" => "hexagon",
        "octagon" => "octagon",
        "pentagon" => "pentagon",
        "can" => "can",
        "paper" | "foldedCorner" => "foldedCorner",
        "quad-bevel" | "bevel" => "bevel",
        "flowchart-process" | "flowChartProcess" => "flowChartProcess",
        "flowchart-decision" | "flowChartDecision" => "flowChartDecision",
        "flowchart-terminator" | "flowChartTerminator" => "flowChartTerminator",
        "flowchart-data" | "flowChartInputOutput" => "flowChartInputOutput",
        "flowchart-document" | "flowChartDocument" => "flowChartDocument",
        "flowchart-multidocument" | "flowChartMultidocument" => "flowChartMultidocument",
        "flowchart-preparation" | "flowChartPreparation" => "flowChartPreparation",
        "flowchart-predefined-process" | "flowChartPredefinedProcess" => {
            "flowChartPredefinedProcess"
        }
        "flowchart-alternate-process" | "flowChartAlternateProcess" => "flowChartAlternateProcess",
        "flowchart-connector" | "flowChartConnector" => "flowChartConnector",
        "flowchart-magnetic-disk" | "flowChartMagneticDisk" => "flowChartMagneticDisk",
        "right-arrow" | "rightArrow" => "rightArrow",
        "left-arrow" | "leftArrow" => "leftArrow",
        "up-arrow" | "upArrow" => "upArrow",
        "down-arrow" | "downArrow" => "downArrow",
        "pentagon-right" | "homePlate" => "homePlate",
        "chevron" => "chevron",
        _ => "unsupported",
    }
}

/// The graphic properties of a document's styles (`style:family="graphic"`,
/// presentation styles too), by style name, each with its parent's name,
/// and the default graphic style's.
struct GraphicStyles {
    styles: HashMap<String, (Option<String>, HashMap<String, String>)>,
    default: HashMap<String, String>,
}

impl GraphicStyles {
    fn read(content: &Document, styles: Option<&Document>) -> Self {
        let mut read = GraphicStyles {
            styles: HashMap::new(),
            default: HashMap::new(),
        };
        for document in std::iter::once(content).chain(styles) {
            for style in document.descendants().filter(|n| {
                (n.has_tag_name("style") || n.has_tag_name("default-style"))
                    && matches!(attr(*n, "family"), Some("graphic" | "presentation"))
            }) {
                let properties: HashMap<String, String> = style
                    .children()
                    .find(|c| c.has_tag_name("graphic-properties"))
                    .map(|p| {
                        p.attributes()
                            .map(|a| (a.name().to_string(), a.value().to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                if style.has_tag_name("default-style") {
                    if attr(style, "family") == Some("graphic") {
                        read.default = properties;
                    }
                } else if let Some(name) = attr(style, "name") {
                    let parent = attr(style, "parent-style-name").map(str::to_string);
                    read.styles.insert(name.to_string(), (parent, properties));
                }
            }
        }
        read
    }

    /// A style's property: its own, its parents' (a bounded chain), then
    /// the default graphic style's.
    fn get(&self, style: Option<&str>, name: &str) -> Option<&str> {
        let mut next = style;
        for _ in 0..32 {
            let Some((parent, properties)) = next.and_then(|s| self.styles.get(s)) else {
                break;
            };
            if let Some(value) = properties.get(name) {
                return Some(value);
            }
            next = parent.as_deref();
        }
        self.default.get(name).map(String::as_str)
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS: &str = r#"xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0""#;

    #[test]
    fn lengths_and_transforms_read_in_emu() {
        assert_eq!(length("2.5cm"), Some(900_000));
        assert_eq!(length("10mm"), Some(360_000));
        assert_eq!(length("1in"), Some(914_400));
        assert_eq!(length("12pt"), Some(152_400));
        assert_eq!(length("96px"), Some(914_400));
        assert_eq!(length("1em"), None);
        assert_eq!(
            translation("rotate (1.5707963267949) translate (1in 2.5cm)"),
            Some((914_400, 900_000))
        );
        assert_eq!(translation("rotate (1.57)"), None);
    }

    #[test]
    fn libreoffice_types_map_to_presets() {
        assert_eq!(
            custom_shape_preset("flowchart-decision"),
            "flowChartDecision"
        );
        assert_eq!(custom_shape_preset("ooxml-chevron"), "chevron");
        assert_eq!(custom_shape_preset("round-rectangle"), "roundRect");
        // A type without a preset of the same figure is drawn as its box.
        assert_eq!(custom_shape_preset("mso-spt100"), "unsupported");
    }

    /// A style's property comes from the style, then its parents, then the
    /// default graphic style.
    #[test]
    fn graphic_styles_follow_their_parents() {
        let xml = format!(
            r##"<office:document {NS}><office:styles><style:default-style style:family="graphic"><style:graphic-properties svg:stroke-color="#111111" draw:fill-color="#222222"/></style:default-style><style:style style:name="base" style:family="graphic"><style:graphic-properties draw:fill-color="#333333"/></style:style><style:style style:name="gr1" style:family="graphic" style:parent-style-name="base"><style:graphic-properties draw:marker-end="Arrow"/></style:style></office:styles></office:document>"##
        );
        let dom = Document::parse(&xml).unwrap();
        let styles = GraphicStyles::read(&dom, None);
        assert_eq!(styles.get(Some("gr1"), "marker-end"), Some("Arrow"));
        assert_eq!(styles.get(Some("gr1"), "fill-color"), Some("#333333"));
        assert_eq!(styles.get(Some("gr1"), "stroke-color"), Some("#111111"));
        assert_eq!(styles.get(None, "fill-color"), Some("#222222"));
    }

    /// Two shapes a connector joins are one drawing, a group another; the
    /// connector drawn right to left is flipped, and the flowchart follows
    /// its sites and its end marker.
    #[test]
    fn shapes_joined_and_grouped_are_drawn() {
        let xml = format!(
            r##"<office:document {NS}><office:automatic-styles><style:style style:name="gr1" style:family="graphic"><style:graphic-properties draw:fill="solid" draw:fill-color="#ff0000"/></style:style><style:style style:name="gr2" style:family="graphic"><style:graphic-properties svg:stroke-color="#000000" draw:marker-end="Arrow"/></style:style></office:automatic-styles><draw:page><draw:custom-shape draw:style-name="gr1" draw:name="B" draw:id="b" svg:x="3in" svg:y="1in" svg:width="1in" svg:height="0.5in"><text:p>Finish</text:p><draw:enhanced-geometry draw:type="diamond"/></draw:custom-shape><draw:custom-shape draw:style-name="gr1" draw:name="A" draw:id="a" svg:x="1in" svg:y="1in" svg:width="1in" svg:height="0.5in"><text:p>Start</text:p><draw:enhanced-geometry draw:type="flowchart-process"/></draw:custom-shape><draw:connector draw:style-name="gr2" draw:type="line" draw:start-shape="b" draw:end-shape="a" svg:x1="3in" svg:y1="1.25in" svg:x2="2in" svg:y2="1.25in"/><draw:custom-shape svg:x="0in" svg:y="5in" svg:width="1in" svg:height="1in"><text:p>Alone</text:p></draw:custom-shape><draw:g><draw:rect svg:x="1in" svg:y="3in" svg:width="1in" svg:height="1in"/><draw:ellipse svg:x="3in" svg:y="3in" svg:width="1in" svg:height="1in"/></draw:g></draw:page></office:document>"##
        );
        let dom = Document::parse(&xml).unwrap();
        let page = dom.descendants().find(|n| n.has_tag_name("page")).unwrap();
        let found = OdfDrawings::find(page, false);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].len(), 3, "the joined shapes and their connector");
        assert!(is_group(found[1][0]));
        let first = page.first_element_child().unwrap();
        assert_eq!(OdfDrawings::starting_at(first), Some(found[0].clone()));
        let second = first.next_sibling_element().unwrap();
        assert_eq!(OdfDrawings::starting_at(second), None);

        let context = OdfDrawings::read(&dom, None, true, crate::DiagramFormat::Mermaid);
        let xml = context.drawingml(&found[0]);
        assert!(
            xml.contains(r#"<a:xfrm flipH="1"><a:off x="1828800""#),
            "{xml}"
        );
        let drawn = context.draw(&found[0]).expect("drawn");
        assert_eq!((drawn.image.width, drawn.image.height), (288, 48));
        let svg = String::from_utf8(drawn.image.data).unwrap();
        assert!(svg.contains(r##"fill="#FF0000""##), "{svg}");
        assert!(svg.contains(">Start</text>"), "{svg}");
        assert_eq!(
            drawn.diagram,
            Some((
                "mermaid".to_string(),
                "flowchart TD\n  B[\"Finish\"] --> A[\"Start\"]".to_string()
            ))
        );
        let group = context.draw(&found[1]).expect("drawn");
        assert_eq!((group.image.width, group.image.height), (288, 96));
        let svg = String::from_utf8(group.image.data).unwrap();
        // LibreOffice's default fill and outline.
        assert!(
            svg.contains(r##"fill="#729FCF" stroke="#3465A4""##),
            "{svg}"
        );
        assert!(group.diagram.is_none());
    }
}
