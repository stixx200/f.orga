//! draw.io import of the organization chart: parses a `.drawio` / mxGraph XML file (plain or compressed) safely into the
//! scene of an `imported` chart definition and proposes the bindings of the function boxes to the office catalog.
//!
//! Safe by construction: no DTD or entity declarations (rejected), size limit, depth and node limits, compressed content
//! is inflated with a limit; only vertices and edges are read (geometry, text without markup, colours, dashed lines).
//! Names in the holder boxes of the file are NOT taken over (only for boxes of external roles, e.g. the city, which are
//! no members of the brigade); the holders are always resolved from the office assignments.

use std::collections::{HashMap, HashSet};
use std::io::Read;

use quick_xml::events::Event;
use quick_xml::Reader;
use serde_json::{json, Value};

pub const MAX_BYTES: usize = 5 * 1024 * 1024;
/// Inflated size of one compressed diagram, and of all of them together.
const MAX_INFLATED: u64 = 5 * 1024 * 1024;
const MAX_INFLATED_TOTAL: u64 = 20 * 1024 * 1024;
const MAX_PAGES: usize = 10;
const MAX_ATTRS_PER_ELEMENT: usize = 64;
const MAX_ATTRS_TOTAL: usize = 400_000;
/// Text, comments and processing instructions of one XML document.
const MAX_CONTENT_BYTES: usize = 6 * 1024 * 1024;
/// Coordinates and sizes of the file are clamped to this range.
const LIMIT: f64 = 100_000.0;
const MAX_DEPTH: usize = 64;
const MAX_ELEMENTS: usize = 400_000;
const MAX_CELLS: usize = 6000;
const MAX_NODES: usize = 3000;
const MAX_EDGES: usize = 3000;

#[derive(Debug, PartialEq, Eq)]
pub enum ImportError {
    TooLarge,
    InvalidFile,
    ForbiddenDtd,
    NotMxGraph,
    NoShapes,
    TooManyShapes,
}

impl ImportError {
    pub fn code(&self) -> &'static str {
        match self {
            ImportError::TooLarge => "orgchart.tooLarge",
            ImportError::InvalidFile => "orgchart.invalidFile",
            ImportError::ForbiddenDtd => "orgchart.forbiddenDtd",
            ImportError::NotMxGraph => "orgchart.notMxGraph",
            ImportError::NoShapes => "orgchart.noShapes",
            ImportError::TooManyShapes => "orgchart.tooManyShapes",
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Minimal DOM
// ---------------------------------------------------------------------------------------------------------------

#[derive(Default, Debug)]
struct Element {
    name: String,
    attrs: HashMap<String, String>,
    children: Vec<Element>,
    text: String,
}

fn parse_dom(xml: &str) -> Result<Element, ImportError> {
    let mut reader = Reader::from_str(xml);
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    let mut count = 0usize;
    let mut attrs_total = 0usize;
    let mut content = 0usize;
    loop {
        let event = reader.read_event().map_err(|_| ImportError::InvalidFile)?;
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::DocType(_) => return Err(ImportError::ForbiddenDtd),
            Event::Start(e) | Event::Empty(e) => {
                count += 1;
                if count > MAX_ELEMENTS || stack.len() >= MAX_DEPTH {
                    return Err(ImportError::TooManyShapes);
                }
                let mut element = Element {
                    name: String::from_utf8_lossy(e.name().as_ref()).to_string(),
                    ..Default::default()
                };
                // The default duplicate check of the attribute iterator is quadratic: off, and the count is capped instead.
                for attr in e.attributes().with_checks(false) {
                    let attr = attr.map_err(|_| ImportError::InvalidFile)?;
                    attrs_total += 1;
                    if element.attrs.len() >= MAX_ATTRS_PER_ELEMENT || attrs_total > MAX_ATTRS_TOTAL {
                        return Err(ImportError::TooManyShapes);
                    }
                    let key = String::from_utf8_lossy(attr.key.as_ref()).to_string();
                    let value = attr.decode_and_unescape_value(reader.decoder()).map_err(|_| ImportError::InvalidFile)?.to_string();
                    element.attrs.insert(key, value);
                }
                if empty {
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(element),
                        None if root.is_none() => root = Some(element),
                        None => return Err(ImportError::InvalidFile),
                    }
                } else {
                    stack.push(element);
                }
            }
            Event::End(_) => {
                let element = stack.pop().ok_or(ImportError::InvalidFile)?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(element),
                    None if root.is_none() => root = Some(element),
                    None => return Err(ImportError::InvalidFile),
                }
            }
            Event::Comment(c) => {
                content += c.len();
                if content > MAX_CONTENT_BYTES {
                    return Err(ImportError::TooLarge);
                }
            }
            Event::PI(p) => {
                content += p.len();
                if content > MAX_CONTENT_BYTES {
                    return Err(ImportError::TooLarge);
                }
            }
            Event::Text(t) => {
                content += t.len();
                if content > MAX_CONTENT_BYTES {
                    return Err(ImportError::TooLarge);
                }
                if let Some(top) = stack.last_mut() {
                    let text = t.unescape().map_err(|_| ImportError::InvalidFile)?;
                    if top.text.len() + text.len() <= MAX_BYTES * 2 {
                        top.text.push_str(&text);
                    } else {
                        return Err(ImportError::TooLarge);
                    }
                }
            }
            Event::CData(c) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&String::from_utf8_lossy(&c));
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err(ImportError::InvalidFile);
    }
    root.ok_or(ImportError::InvalidFile)
}

/// `<diagram>` text: base64, raw deflate, URL-encoded XML.
fn inflate_diagram(text: &str, budget: &mut u64) -> Result<String, ImportError> {
    use base64::Engine;
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|_| ImportError::InvalidFile)?;
    let mut inflated = Vec::new();
    flate2::read::DeflateDecoder::new(raw.as_slice())
        .take(MAX_INFLATED + 1)
        .read_to_end(&mut inflated)
        .map_err(|_| ImportError::InvalidFile)?;
    *budget += inflated.len() as u64;
    if inflated.len() as u64 > MAX_INFLATED || *budget > MAX_INFLATED_TOTAL {
        return Err(ImportError::TooLarge);
    }
    let encoded = String::from_utf8(inflated).map_err(|_| ImportError::InvalidFile)?;
    Ok(percent_encoding::percent_decode_str(&encoded).decode_utf8().map_err(|_| ImportError::InvalidFile)?.to_string())
}

// ---------------------------------------------------------------------------------------------------------------
// Cells
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct Cell {
    id: String,
    parent: String,
    value: String,
    style: HashMap<String, String>,
    vertex: bool,
    edge: bool,
    source: Option<String>,
    target: Option<String>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    points: Vec<(f64, f64)>,
    source_point: Option<(f64, f64)>,
    target_point: Option<(f64, f64)>,
}

/// Finite number clamped to the sane range (NaN and infinity become 0).
fn num(attrs: &HashMap<String, String>, key: &str) -> f64 {
    attrs.get(key).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite()).unwrap_or(0.0).clamp(-LIMIT, LIMIT)
}

/// Finite style number or `None`.
fn style_num(style: &HashMap<String, String>, key: &str) -> Option<f64> {
    style.get(key).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite())
}

fn parse_style(style: &str) -> HashMap<String, String> {
    style
        .split(';')
        .filter_map(|part| part.split_once('=').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
        .chain(style.split(';').filter(|p| !p.contains('=') && !p.is_empty()).map(|p| (p.trim().to_string(), String::new())))
        .collect()
}

fn collect_cells(model: &Element, out: &mut Vec<Cell>) -> Result<(), ImportError> {
    let root = model.children.iter().find(|c| c.name == "root").ok_or(ImportError::NotMxGraph)?;
    for child in &root.children {
        // `object` / `UserObject` wrap a cell and carry its id and label.
        let (wrapper, cell) = match child.name.as_str() {
            "mxCell" => (None, child),
            "object" | "UserObject" => match child.children.iter().find(|c| c.name == "mxCell") {
                Some(inner) => (Some(child), inner),
                None => continue,
            },
            _ => continue,
        };
        let source = wrapper.unwrap_or(cell);
        let mut c = Cell {
            id: source.attrs.get("id").or_else(|| cell.attrs.get("id")).cloned().unwrap_or_default(),
            parent: cell.attrs.get("parent").cloned().unwrap_or_default(),
            value: wrapper
                .and_then(|w| w.attrs.get("label").cloned())
                .or_else(|| cell.attrs.get("value").cloned())
                .unwrap_or_default(),
            style: parse_style(cell.attrs.get("style").map(String::as_str).unwrap_or("")),
            vertex: cell.attrs.get("vertex").is_some_and(|v| v == "1"),
            edge: cell.attrs.get("edge").is_some_and(|v| v == "1"),
            source: cell.attrs.get("source").cloned(),
            target: cell.attrs.get("target").cloned(),
            ..Default::default()
        };
        if let Some(geo) = cell.children.iter().find(|g| g.name == "mxGeometry") {
            c.x = num(&geo.attrs, "x");
            c.y = num(&geo.attrs, "y");
            c.w = num(&geo.attrs, "width").max(0.0);
            c.h = num(&geo.attrs, "height").max(0.0);
            for p in &geo.children {
                match (p.name.as_str(), p.attrs.get("as").map(String::as_str)) {
                    ("mxPoint", Some("sourcePoint")) => c.source_point = Some((num(&p.attrs, "x"), num(&p.attrs, "y"))),
                    ("mxPoint", Some("targetPoint")) => c.target_point = Some((num(&p.attrs, "x"), num(&p.attrs, "y"))),
                    ("Array", _) => {
                        for pt in p.children.iter().filter(|c| c.name == "mxPoint") {
                            c.points.push((num(&pt.attrs, "x"), num(&pt.attrs, "y")));
                        }
                    }
                    _ => {}
                }
            }
        }
        if out.len() >= MAX_CELLS {
            return Err(ImportError::TooManyShapes);
        }
        out.push(c);
    }
    Ok(())
}

/// A diagram (page) of the file.
pub struct Page {
    pub name: String,
    cells: Vec<Cell>,
}

/// Parses the file into its pages. Rejects everything that is not mxGraph.
pub fn parse_file(xml: &str) -> Result<Vec<Page>, ImportError> {
    if xml.len() > MAX_BYTES {
        return Err(ImportError::TooLarge);
    }
    let root = parse_dom(xml)?;
    let mut pages = Vec::new();
    let mut inflated_total = 0u64;
    match root.name.as_str() {
        "mxfile" => {
            if root.children.iter().filter(|c| c.name == "diagram").count() > MAX_PAGES {
                return Err(ImportError::TooManyShapes);
            }
            for diagram in root.children.iter().filter(|c| c.name == "diagram") {
                let mut cells = Vec::new();
                if let Some(model) = diagram.children.iter().find(|c| c.name == "mxGraphModel") {
                    collect_cells(model, &mut cells)?;
                } else if !diagram.text.trim().is_empty() {
                    let model = parse_dom(&inflate_diagram(&diagram.text, &mut inflated_total)?)?;
                    if model.name != "mxGraphModel" {
                        return Err(ImportError::NotMxGraph);
                    }
                    collect_cells(&model, &mut cells)?;
                }
                pages.push(Page { name: diagram.attrs.get("name").cloned().unwrap_or_default(), cells });
            }
        }
        "mxGraphModel" => {
            let mut cells = Vec::new();
            collect_cells(&root, &mut cells)?;
            pages.push(Page { name: String::new(), cells });
        }
        _ => return Err(ImportError::NotMxGraph),
    }
    if pages.iter().all(|p| p.cells.iter().all(|c| !c.vertex)) {
        return Err(ImportError::NoShapes);
    }
    Ok(pages)
}

// ---------------------------------------------------------------------------------------------------------------
// Text and colours
// ---------------------------------------------------------------------------------------------------------------

/// Label without markup: block elements and `<br>` become line breaks, entities are decoded.
pub fn plain_text(value: &str) -> String {
    let mut out = String::new();
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        // A tag starts with a letter, `/` or `!`; any other `<` is text.
        if c == '<' && chars.peek().is_some_and(|n| n.is_ascii_alphabetic() || *n == '/' || *n == '!') {
            let mut tag = String::new();
            let mut closed = false;
            for t in chars.by_ref() {
                if t == '>' {
                    closed = true;
                    break;
                }
                tag.push(t);
            }
            if !closed {
                // A stray `<` is text, not a tag.
                out.push('<');
                out.push_str(&tag);
                continue;
            }
            let name = tag.trim_start_matches('/').split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("").to_ascii_lowercase();
            if matches!(name.as_str(), "br" | "div" | "p" | "li") && !out.ends_with('\n') && !out.is_empty() {
                out.push('\n');
            }
        } else {
            out.push(c);
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    let lines: Vec<&str> = decoded.lines().map(str::trim).collect();
    lines.join("\n").trim().chars().take(300).collect()
}

/// `#rgb`/`#rrggbb` -> `#rrggbb`; `light-dark(a, b)` -> first; `none` -> `none`; anything else -> fallback.
pub fn normalize_color(value: Option<&str>, fallback: &str) -> String {
    let Some(raw) = value.map(str::trim) else { return fallback.to_string() };
    let raw = raw
        .strip_prefix("light-dark(")
        .and_then(|r| r.split(',').next())
        .map(str::trim)
        .unwrap_or(raw);
    if raw.eq_ignore_ascii_case("none") {
        return "none".into();
    }
    if let Some(hex) = raw.strip_prefix('#') {
        if hex.chars().all(|c| c.is_ascii_hexdigit()) {
            match hex.len() {
                6 => return format!("#{}", hex.to_ascii_lowercase()),
                3 => return format!("#{}", hex.chars().flat_map(|c| [c, c]).collect::<String>().to_ascii_lowercase()),
                _ => {}
            }
        }
    }
    fallback.to_string()
}

fn rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let h = hex.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    Some((u8::from_str_radix(&h[0..2], 16).ok()?, u8::from_str_radix(&h[2..4], 16).ok()?, u8::from_str_radix(&h[4..6], 16).ok()?))
}

fn is_light_grey(hex: &str) -> bool {
    rgb(hex).is_some_and(|(r, g, b)| r >= 0xe0 && r.abs_diff(g) < 8 && g.abs_diff(b) < 8)
}

fn is_orange(hex: &str) -> bool {
    rgb(hex).is_some_and(|(r, g, b)| r >= 0xe0 && (0x80..=0xc8).contains(&g) && b <= 0x60)
}

// ---------------------------------------------------------------------------------------------------------------
// Scene
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SceneNode {
    pub id: String,
    pub kind: &'static str,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub text: String,
    pub fill: String,
    pub stroke: String,
    pub color: String,
    pub font_size: f64,
    pub bold: bool,
    pub holder_of: Option<String>,
    pub external: bool,
    /// Header (department / column) a node lies under.
    pub column: Option<String>,
    pub source_id: String,
}

pub struct Scene {
    pub nodes: Vec<SceneNode>,
    pub edges: Vec<Value>,
    pub width: f64,
    pub height: f64,
}

fn r1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn absolute(cells: &HashMap<&str, &Cell>, cell: &Cell) -> (f64, f64) {
    let (mut x, mut y) = (cell.x, cell.y);
    let mut parent = cell.parent.as_str();
    for _ in 0..MAX_DEPTH {
        match cells.get(parent) {
            Some(p) if p.vertex => {
                x += p.x;
                y += p.y;
                parent = p.parent.as_str();
            }
            _ => break,
        }
    }
    (x.clamp(-LIMIT, LIMIT), y.clamp(-LIMIT, LIMIT))
}

fn overlap_x(a: &SceneNode, b: &SceneNode) -> f64 {
    let left = a.x.max(b.x);
    let right = (a.x + a.w).min(b.x + b.w);
    ((right - left) / a.w.min(b.w).max(1.0)).max(0.0)
}

/// Builds the scene of a page: vertices as boxes (title / holder / band), edges as routed polylines.
pub fn build_scene(page: &Page) -> Result<Scene, ImportError> {
    let by_id: HashMap<&str, &Cell> = page.cells.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut nodes: Vec<SceneNode> = Vec::new();
    let mut abs_of: HashMap<&str, (f64, f64, f64, f64)> = HashMap::new();
    for cell in page.cells.iter().filter(|c| c.vertex) {
        let (x, y) = absolute(&by_id, cell);
        abs_of.insert(cell.id.as_str(), (x, y, cell.w, cell.h));
        let style = &cell.style;
        let is_image = style.contains_key("image") || style.get("shape").is_some_and(|s| s == "image");
        let container = style.contains_key("group") || (cell.value.is_empty() && !style.contains_key("fillColor") && !style.contains_key("strokeColor"));
        if is_image || cell.w <= 0.0 || cell.h <= 0.0 || container {
            continue;
        }
        let fill = normalize_color(style.get("fillColor").map(String::as_str), "none");
        let stroke = normalize_color(style.get("strokeColor").map(String::as_str), "#333333");
        let text = plain_text(&cell.value);
        if text.is_empty() && fill == "none" && stroke == "none" {
            continue;
        }
        let font_size = style_num(style, "fontSize").unwrap_or(11.0).clamp(6.0, 40.0);
        nodes.push(SceneNode {
            id: format!("n{}", nodes.len() + 1),
            kind: if text.is_empty() { "band" } else { "title" },
            x: r1(x),
            y: r1(y),
            w: r1(cell.w),
            h: r1(cell.h),
            text,
            fill,
            stroke,
            color: normalize_color(style.get("fontColor").map(String::as_str), "#000000"),
            font_size,
            bold: style.get("fontStyle").and_then(|v| v.parse::<u32>().ok()).is_some_and(|f| f & 1 == 1),
            holder_of: None,
            external: false,
            column: None,
            source_id: cell.id.clone(),
        });
        if nodes.len() > MAX_NODES {
            return Err(ImportError::TooManyShapes);
        }
    }
    if nodes.is_empty() {
        return Err(ImportError::NoShapes);
    }

    // Holder boxes: light grey box directly below a title box.
    let snapshot = nodes.clone();
    for (i, node) in nodes.iter_mut().enumerate() {
        if !is_light_grey(&node.fill) || node.h > 140.0 {
            continue;
        }
        let above = snapshot.iter().enumerate().find(|(j, f)| {
            *j != i && !is_light_grey(&f.fill) && !f.text.is_empty() && (f.y + f.h - node.y).abs() <= 1.5 && overlap_x(node, f) >= 0.5
        });
        if let Some((_, f)) = above {
            node.kind = "holder";
            node.holder_of = Some(f.id.clone());
            // A holder of an external role (city, authority) keeps its text: those people are not members.
            let above_of_f = snapshot.iter().find(|t| (t.y + t.h - f.y).abs() <= 1.5 && overlap_x(f, t) >= 0.5 && !t.text.is_empty() && !is_light_grey(&t.fill));
            node.external = is_orange(&f.fill) || above_of_f.is_some_and(|t| is_orange(&t.fill));
        }
    }
    // Text of members inside holder boxes (also nested text cells) is dropped; empty boxes without fill vanish.
    let holders: Vec<(f64, f64, f64, f64, bool)> =
        nodes.iter().filter(|n| n.kind == "holder").map(|n| (n.x, n.y, n.w, n.h, n.external)).collect();
    nodes.retain_mut(|n| {
        if n.kind == "holder" {
            if !n.external {
                n.text.clear();
            }
            return true;
        }
        let inside = holders.iter().find(|(x, y, w, h, _)| n.fill == "none" && n.x >= *x - 1.0 && n.y >= *y - 1.0 && n.x + n.w <= x + w + 1.0 && n.y + n.h <= y + h + 1.0);
        match inside {
            Some((_, _, _, _, external)) => *external,
            None => true,
        }
    });
    // Order: bands first (backgrounds), then boxes; keeps the draw order of the file within each.
    nodes.sort_by_key(|n| n.kind != "band");

    // External flag of the title box follows its holder (for the binding step).
    let external_titles: HashSet<String> = nodes.iter().filter(|n| n.kind == "holder" && n.external).filter_map(|n| n.holder_of.clone()).collect();
    for n in nodes.iter_mut().filter(|n| external_titles.contains(&n.id)) {
        n.external = true;
    }

    // Edges.
    let node_by_source: HashMap<&str, (f64, f64, f64, f64)> = abs_of.iter().map(|(k, v)| (*k, *v)).collect();
    let mut edges: Vec<Value> = Vec::new();
    for cell in page.cells.iter().filter(|c| c.edge) {
        if edges.len() >= MAX_EDGES {
            return Err(ImportError::TooManyShapes);
        }
        if let Some(points) = route_edge(&by_id, &node_by_source, cell) {
            let stroke = normalize_color(cell.style.get("strokeColor").map(String::as_str), "#555555");
            edges.push(json!({
                "id": format!("e{}", edges.len() + 1),
                "points": points.iter().take(40).map(|(x, y)| json!([r1(*x), r1(*y)])).collect::<Vec<_>>(),
                "color": if stroke == "none" { "#555555".to_string() } else { stroke },
                "dashed": cell.style.get("dashed").is_some_and(|v| v == "1"),
                "width": style_num(&cell.style, "strokeWidth").unwrap_or(1.0).clamp(0.5, 8.0),
            }));
        }
    }

    let width = nodes.iter().map(|n| n.x + n.w).fold(0.0, f64::max);
    let height = nodes.iter().map(|n| n.y + n.h).fold(0.0, f64::max);
    let min_x = nodes.iter().map(|n| n.x).fold(f64::MAX, f64::min);
    let min_y = nodes.iter().map(|n| n.y).fold(f64::MAX, f64::min);
    // Shift into the positive quadrant with a margin.
    let (dx, dy) = (20.0 - min_x, 20.0 - min_y);
    for n in nodes.iter_mut() {
        n.x = r1(n.x + dx);
        n.y = r1(n.y + dy);
    }
    for e in edges.iter_mut() {
        if let Some(points) = e.get_mut("points").and_then(Value::as_array_mut) {
            for p in points.iter_mut() {
                let x = p[0].as_f64().unwrap_or(0.0) + dx;
                let y = p[1].as_f64().unwrap_or(0.0) + dy;
                *p = json!([r1(x), r1(y)]);
            }
        }
    }
    Ok(Scene { nodes, edges, width: r1(width + dx + 20.0), height: r1(height + dy + 20.0) })
}

// ---------------------------------------------------------------------------------------------------------------
// Edge routing (orthogonal)
// ---------------------------------------------------------------------------------------------------------------

type Rect = (f64, f64, f64, f64);

fn anchor(rect: Rect, style: &HashMap<String, String>, prefix: &str, toward: (f64, f64)) -> ((f64, f64), bool) {
    let (x, y, w, h) = rect;
    let fx = style_num(style, &format!("{prefix}X")).map(|v| v.clamp(-1.0, 2.0));
    let fy = style_num(style, &format!("{prefix}Y")).map(|v| v.clamp(-1.0, 2.0));
    let dx = style_num(style, &format!("{prefix}Dx")).unwrap_or(0.0).clamp(-10_000.0, 10_000.0);
    let dy = style_num(style, &format!("{prefix}Dy")).unwrap_or(0.0).clamp(-10_000.0, 10_000.0);
    if let (Some(fx), Some(fy)) = (fx, fy) {
        // Leaves vertically when the anchor lies on the top or bottom edge.
        let vertical = fy <= 0.0 || fy >= 1.0 || !(fx <= 0.0 || fx >= 1.0);
        return ((x + w * fx + dx, y + h * fy + dy), vertical);
    }
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    if toward.1 >= y + h {
        ((cx, y + h), true)
    } else if toward.1 <= y {
        ((cx, y), true)
    } else if toward.0 >= x + w {
        ((x + w, cy), false)
    } else {
        ((x, cy), false)
    }
}

fn route_edge(by_id: &HashMap<&str, &Cell>, rects: &HashMap<&str, Rect>, cell: &Cell) -> Option<Vec<(f64, f64)>> {
    let source = cell.source.as_deref().and_then(|s| rects.get(s)).copied();
    let target = cell.target.as_deref().and_then(|s| rects.get(s)).copied();
    let (px, py) = absolute(by_id, cell);
    let _ = (px, py);
    let offset = {
        let mut x = 0.0;
        let mut y = 0.0;
        let mut parent = cell.parent.as_str();
        for _ in 0..MAX_DEPTH {
            match by_id.get(parent) {
                Some(p) if p.vertex => {
                    x += p.x;
                    y += p.y;
                    parent = p.parent.as_str();
                }
                _ => break,
            }
        }
        (x, y)
    };
    let waypoints: Vec<(f64, f64)> = cell.points.iter().map(|(x, y)| (x + offset.0, y + offset.1)).collect();
    let centre = |r: Rect| (r.0 + r.2 / 2.0, r.1 + r.3 / 2.0);
    let (start, start_vertical) = match (source, cell.source_point) {
        (Some(r), _) => anchor(r, &cell.style, "exit", waypoints.first().copied().or(target.map(centre)).unwrap_or((r.0, r.1 + r.3 + 1.0))),
        (None, Some((x, y))) => ((x + offset.0, y + offset.1), true),
        _ => return None,
    };
    let (end, end_vertical) = match (target, cell.target_point) {
        (Some(r), _) => anchor(r, &cell.style, "entry", waypoints.last().copied().unwrap_or(start)),
        (None, Some((x, y))) => ((x + offset.0, y + offset.1), true),
        _ => return None,
    };
    let mut points = vec![start];
    let mut vertical = start_vertical;
    for next in waypoints.iter().copied().chain(std::iter::once(end)) {
        let last = *points.last().unwrap_or(&start);
        let is_end = next == end;
        if (last.0 - next.0).abs() > 0.5 && (last.1 - next.1).abs() > 0.5 {
            // Elbow: first along the leaving direction.
            if is_end && waypoints.is_empty() && vertical && end_vertical {
                let mid = last.1 + (next.1 - last.1) / 2.0;
                points.push((last.0, mid));
                points.push((next.0, mid));
            } else if is_end && waypoints.is_empty() && !vertical && !end_vertical {
                let mid = last.0 + (next.0 - last.0) / 2.0;
                points.push((mid, last.1));
                points.push((mid, next.1));
            } else if vertical {
                points.push((last.0, next.1));
            } else {
                points.push((next.0, last.1));
            }
            vertical = !vertical;
        }
        points.push(next);
    }
    points.dedup();
    let points: Vec<(f64, f64)> = points.into_iter().map(|(x, y)| (x.clamp(-LIMIT, LIMIT), y.clamp(-LIMIT, LIMIT))).collect();
    (points.len() >= 2).then_some(points)
}

// ---------------------------------------------------------------------------------------------------------------
// Function roles page and binding
// ---------------------------------------------------------------------------------------------------------------

/// A function description card (title box with a description box below it).
#[derive(Debug, Clone)]
pub struct Role {
    pub title: String,
    pub description: String,
}

/// Cards of a page: a coloured box with a title and a light-grey box directly below it with the description.
pub fn roles_of(page: &Page) -> Vec<Role> {
    let by_id: HashMap<&str, &Cell> = page.cells.iter().map(|c| (c.id.as_str(), c)).collect();
    let boxes: Vec<(f64, f64, f64, f64, &Cell)> = page
        .cells
        .iter()
        .filter(|c| c.vertex && c.w > 0.0 && c.h > 0.0 && !plain_text(&c.value).is_empty())
        .map(|c| {
            let (x, y) = absolute(&by_id, c);
            (x, y, c.w, c.h, c)
        })
        .collect();
    let mut roles = Vec::new();
    for (x, y, w, h, c) in &boxes {
        let fill = normalize_color(c.style.get("fillColor").map(String::as_str), "none");
        if is_light_grey(&fill) || fill == "none" {
            continue;
        }
        let below = boxes.iter().find(|(bx, by, bw, _, b)| {
            (by - (y + h)).abs() <= 1.5 && (bx - x).abs() <= 2.0 && (bw - w).abs() <= 2.0 && is_light_grey(&normalize_color(b.style.get("fillColor").map(String::as_str), "none"))
        });
        let title = plain_text(&c.value);
        if let Some((_, _, _, _, d)) = below {
            roles.push(Role { title, description: plain_text(&d.value) });
        }
    }
    roles
}

/// Comparable form of a function title: lower case, `ä` -> `ae` …, `&` -> `und`, without `Abt.`, `AFB`, `FB`.
pub fn normalize_title(title: &str) -> String {
    let lower = title
        .to_lowercase()
        .replace('ä', "ae")
        .replace('ö', "oe")
        .replace('ü', "ue")
        .replace('ß', "ss")
        .replace('&', " und ")
        .replace("stellv.", "stv")
        .replace("stellv ", "stv ");
    let cleaned: String = lower.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    let tokens: Vec<&str> = cleaned.split_whitespace().filter(|t| !matches!(*t, "abt" | "afb" | "fb")).collect();
    tokens.join(" ")
}

/// Title as catalog name: without the prefix `Abt.`, `AFB` read as `FB`.
pub fn canonical_title(title: &str) -> String {
    let trimmed = title.trim();
    let lower = trimmed.to_lowercase();
    let rest = if lower.starts_with("abt.") { trimmed[4..].trim_start() } else { trimmed };
    if rest.to_lowercase().starts_with("afb ") { format!("FB {}", &rest[4..]) } else { rest.to_string() }
}

/// `a-z0-9-` key from a title.
pub fn slug(title: &str) -> String {
    let normalized = normalize_title_keep_prefix(title);
    let mut key = String::new();
    for c in normalized.chars() {
        if c.is_ascii_alphanumeric() {
            key.push(c);
        } else if !key.ends_with('-') && !key.is_empty() {
            key.push('-');
        }
    }
    let key: String = key.trim_end_matches('-').chars().take(60).collect();
    if key.is_empty() {
        // No ASCII letters (e.g. a non-Latin title): a stable key from the title.
        let hash = title.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3));
        return format!("office-{:08x}", hash as u32);
    }
    key
}

fn normalize_title_keep_prefix(title: &str) -> String {
    title.to_lowercase().replace('ä', "ae").replace('ö', "oe").replace('ü', "ue").replace('ß', "ss").replace('&', " ")
}

#[derive(Debug, Clone)]
pub struct Office {
    pub key: String,
    pub de: String,
    pub en: String,
    /// Inactive entries are not matched, but their keys are taken.
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct Department {
    pub id: String,
    pub name: String,
    pub dept_type: String,
}

/// A function the chart needs that the catalog does not have.
#[derive(Debug, Clone)]
pub struct Missing {
    pub key: String,
    pub title: String,
    pub node_ids: Vec<String>,
}

pub struct Bound {
    pub nodes: Vec<Value>,
    pub free_text: Vec<Value>,
    pub missing: Vec<Missing>,
    pub bound: usize,
    pub unbound: usize,
}

/// Short name of an area header ("Sachgebiet Technik & Ausrüstung" -> "Technik & Ausrüstung"): the first word goes when it is
/// the generic word for an area (ends in "gebiet", also a typo like "Schgebiet").
fn area_short(header: &str) -> String {
    let trimmed = header.trim();
    match trimmed.split_once(char::is_whitespace) {
        Some((first, rest)) if first.to_lowercase().ends_with("gebiet") && !rest.trim().is_empty() => rest.trim().to_string(),
        _ => trimmed.to_string(),
    }
}

/// Wording of the chart that stands for a generic catalog key (names normalised like `normalize_title`, de and en). The
/// key is only used when the catalog has it, otherwise it is the proposed key of the new entry.
const ALIASES: &[(&str, &[&str])] = &[
    ("treasurer", &["kassierer", "kassenwart", "treasurer"]),
    ("youth-warden", &["jugendwart", "jugendfeuerwehrwart", "youth warden"]),
    ("equipment-officer", &["geraete und fahrzeugwart", "geratewart", "equipment officer"]),
];

fn tokens_of(name: &str) -> HashSet<String> {
    normalize_title(name)
        .split_whitespace()
        .filter(|t| !matches!(*t, "abteilung" | "feuerwehr" | "ff"))
        .map(str::to_string)
        .collect()
}

/// Department of a column header ("Abteilung X", "Jugendfeuerwehr"): unique match by name tokens and type.
pub fn match_department(header: &str, departments: &[Department]) -> Option<String> {
    let wanted = tokens_of(header);
    if wanted.is_empty() {
        return None;
    }
    let is_youth = normalize_title(header).contains("jugend");
    let mut candidates: Vec<&Department> = departments.iter().filter(|d| tokens_of(&d.name).is_superset(&wanted)).collect();
    if let Some(exact) = candidates.iter().find(|d| tokens_of(&d.name) == wanted) {
        return Some(exact.id.clone());
    }
    let preferred = if is_youth { "youth" } else { "operational" };
    if candidates.iter().any(|d| d.dept_type == preferred) {
        candidates.retain(|d| d.dept_type == preferred);
    }
    (candidates.len() == 1).then(|| candidates[0].id.clone())
}

/// Binds the function boxes: for every title box that has a holder box, find the catalog office by name, and the
/// department by the column (header box) the box lies under. Returns the nodes as JSON for the scene.
pub fn bind_nodes(scene: &mut Scene, offices: &[Office], departments: &[Department], roles: &[Role]) -> Bound {
    // Names that two active offices share stay unbound (ambiguous) instead of depending on the order.
    let mut names: HashMap<String, Vec<&Office>> = HashMap::new();
    for o in offices.iter().filter(|o| o.active) {
        for name in [normalize_title(&o.de), normalize_title(&o.en)] {
            if !name.is_empty() {
                let list = names.entry(name).or_default();
                if !list.iter().any(|x| x.key == o.key) {
                    list.push(o);
                }
            }
        }
    }
    let by_name: HashMap<String, &Office> = names.into_iter().filter(|(_, v)| v.len() == 1).map(|(n, v)| (n, v[0])).collect();
    let alias: HashMap<String, &str> =
        ALIASES.iter().flat_map(|(k, names)| names.iter().map(move |n| (normalize_title(n), *k))).collect();
    let role_of: HashMap<String, &Role> = roles.iter().map(|r| (normalize_title(&r.title), r)).collect();
    let role_titles: HashSet<String> = role_of.keys().cloned().collect();
    let taken: HashSet<&str> = offices.iter().map(|o| o.key.as_str()).collect();

    // Column headers: a box ("Abteilung X" or "Jugendfeuerwehr") with a function box and a holder below it.
    struct Header {
        x: f64,
        y: f64,
        w: f64,
        title: String,
    }
    let titles: Vec<SceneNode> = scene.nodes.iter().filter(|n| n.kind == "title").cloned().collect();
    let holder_ids: HashSet<String> = scene.nodes.iter().filter_map(|n| n.holder_of.clone()).collect();
    let mut headers: Vec<Header> = Vec::new();
    for top in &titles {
        let key = normalize_title(&top.text);
        if !(key.starts_with("abteilung ") || key == "jugendfeuerwehr") || holder_ids.contains(&top.id) {
            continue;
        }
        let below = titles.iter().find(|f| (f.y - (top.y + top.h)).abs() <= 1.5 && overlap_x(top, f) >= 0.5 && holder_ids.contains(&f.id));
        if below.is_some() {
            headers.push(Header { x: top.x, y: top.y, w: top.w, title: top.text.clone() });
        }
    }
    let matrix_top = headers.iter().map(|h| h.y).fold(f64::MAX, f64::min);

    let mut missing: Vec<Missing> = Vec::new();
    let mut bound = 0usize;
    let mut unbound = 0usize;
    let mut out: Vec<Value> = Vec::new();
    // A column reaches from its header down while boxes follow each other (gaps up to 150): boxes far below the
    // matrix are not part of the column just because they lie in its x range.
    let extents: Vec<f64> = headers
        .iter()
        .map(|h| {
            let mut inside: Vec<(f64, f64)> = scene
                .nodes
                .iter()
                .filter(|n| n.kind != "band" && n.y >= h.y && n.x + n.w / 2.0 >= h.x && n.x + n.w / 2.0 <= h.x + h.w)
                .map(|n| (n.y, n.y + n.h))
                .collect();
            inside.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut bottom = h.y;
            for (top, end) in inside {
                if top - bottom > 150.0 {
                    break;
                }
                bottom = bottom.max(end);
            }
            bottom
        })
        .collect();
    for node in scene.nodes.iter_mut() {
        if node.kind == "title" {
            node.column = headers
                .iter()
                .zip(&extents)
                .find(|(h, bottom)| node.y >= h.y && node.y <= **bottom && node.x + node.w / 2.0 >= h.x && node.x + node.w / 2.0 <= h.x + h.w)
                .map(|(h, _)| h.title.clone());
        }
    }
    let header_titles: HashSet<String> = headers.iter().map(|h| h.title.clone()).collect();
    // Area of a function box: the header box (without holders, not a department header) that sits directly above it, e.g.
    // the green "Sachgebiet Technik & Ausrüstung" over the deputy of that area. A function that occurs in several areas
    // ("stellv. Kommandant" once per area, each with its own deputy) is one office per area, never one shared office.
    let mut area_header_ids: HashSet<String> = HashSet::new();
    let area_of: HashMap<String, String> = titles
        .iter()
        .filter(|f| holder_ids.contains(&f.id) && !f.external)
        .filter_map(|f| {
            let above = titles.iter().find(|a| {
                (a.y + a.h - f.y).abs() <= 1.5
                    && overlap_x(a, f) >= 0.5
                    && !holder_ids.contains(&a.id)
                    && !a.external
                    && !header_titles.contains(&a.text)
                    && !is_orange(&a.fill)
                    && !is_light_grey(&a.fill)
                    && !a.text.is_empty()
            })?;
            area_header_ids.insert(above.id.clone());
            Some((f.id.clone(), area_short(&above.text)))
        })
        .collect();
    let mut areas_of_title: HashMap<String, HashSet<String>> = HashMap::new();
    for f in titles.iter().filter(|f| holder_ids.contains(&f.id) && !f.external) {
        if let Some(area) = area_of.get(&f.id) {
            areas_of_title.entry(normalize_title(&f.text)).or_default().insert(normalize_title(area));
        }
    }
    let split_titles: HashSet<String> = areas_of_title.into_iter().filter(|(_, areas)| areas.len() >= 2).map(|(k, _)| k).collect();
    let mut free_text: Vec<Value> = Vec::new();
    let header_departments: HashMap<String, Option<String>> =
        headers.iter().map(|h| (h.title.clone(), match_department(&h.title, departments))).collect();

    for node in &scene.nodes {
        let mut value = json!({
            "id": node.id,
            "kind": node.kind,
            "x": node.x, "y": node.y, "w": node.w, "h": node.h,
            "fill": node.fill, "stroke": node.stroke, "color": node.color,
            "fontSize": node.font_size, "bold": node.bold,
        });
        if !node.text.is_empty() {
            value["text"] = json!({ "de": node.text });
        }
        if let Some(h) = &node.holder_of {
            value["holderOf"] = json!(h);
        }
        if let Some(c) = &node.column {
            value["column"] = json!(c);
        }
        let is_function = node.kind == "title" && holder_ids.contains(&node.id) && !node.external;
        if let Some(area) = area_of.get(&node.id) {
            value["area"] = json!(area);
        }
        if is_function {
            let key = normalize_title(&node.text);
            let department: Option<String> = node.column.as_ref().and_then(|c| header_departments.get(c).cloned().flatten());
            let column_unmatched = node.column.is_some() && department.is_none();
            if let Some(role) = role_of.get(&key) {
                value["description"] = json!({ "de": role.description });
            }
            let area = area_of.get(&node.id).filter(|_| split_titles.contains(&key));
            let base_key = by_name.get(&key).map(|o| o.key.clone()).or_else(|| alias.get(&key).map(|k| k.to_string()).filter(|k| offices.iter().any(|o| &o.key == k && o.active)));
            let variant_title = area.map(|a| format!("{} ({})", canonical_title(role_of.get(&key).map(|r| r.title.as_str()).unwrap_or(&node.text)), a));
            let found = match &variant_title {
                // One office per area: found by its own name (a former import created it), never the shared generic office.
                Some(title) => by_name.get(&normalize_title(title)).map(|o| o.key.clone()),
                None => base_key.clone(),
            };
            if let Some(office) = found.filter(|_| !column_unmatched) {
                value["binding"] = json!({ "office": office, "departmentId": department });
                bound += 1;
            } else if !column_unmatched && (role_titles.contains(&key) || node.column.is_some() || node.y >= matrix_top || variant_title.is_some()) {
                // A function the catalog lacks: proposed as new entry (suggested binding, not yet valid).
                let plain_title = role_of.get(&key).map(|r| r.title.clone()).unwrap_or_else(|| canonical_title(&node.text));
                let title = variant_title.clone().unwrap_or_else(|| plain_title.clone());
                let proposed = match (&variant_title, area) {
                    (Some(_), Some(a)) => slug(&format!("{} {}", base_key.clone().unwrap_or_else(|| slug(&plain_title)), a)),
                    _ => alias.get(&key).map(|k| k.to_string()).unwrap_or_else(|| slug(&title)),
                };
                let proposed = if taken.contains(proposed.as_str()) && !alias.contains_key(&key) { format!("{proposed}-2") } else { proposed };
                value["suggested"] = json!({ "office": proposed, "departmentId": department });
                match missing.iter_mut().find(|m| m.key == proposed) {
                    Some(m) => m.node_ids.push(node.id.clone()),
                    None => missing.push(Missing { key: proposed, title, node_ids: vec![node.id.clone()] }),
                }
                unbound += 1;
            } else {
                unbound += 1;
            }
        }
        // Free text (neither a function box with holders, nor a column header, an external role or a known function title)
        // may contain a name: the admin has to keep it explicitly.
        let key = normalize_title(&node.text);
        let known = by_name.contains_key(&key) || alias.contains_key(&key) || role_titles.contains(&key);
        if node.kind == "title" && !node.text.is_empty() && !holder_ids.contains(&node.id) && !node.external && !is_orange(&node.fill) && !header_titles.contains(&node.text) && !area_header_ids.contains(&node.id) && !known {
            value["review"] = json!(true);
            free_text.push(json!({ "id": node.id, "text": node.text }));
        }
        out.push(value);
    }
    // Functions of the roles page that no box uses and the catalog lacks.
    for role in roles {
        let key = normalize_title(&role.title);
        if by_name.contains_key(&key) || alias.contains_key(&key) {
            continue;
        }
        let proposed = alias.get(&key).map(|k| k.to_string()).unwrap_or_else(|| slug(&role.title));
        if !proposed.is_empty() && !taken.contains(proposed.as_str()) && !missing.iter().any(|m| m.key == proposed) {
            missing.push(Missing { key: proposed, title: role.title.clone(), node_ids: vec![] });
        }
    }
    Bound { nodes: out, free_text, missing, bound, unbound }
}

/// Whole import: picks the chart page (the one with the most boxes), the other pages provide the function descriptions.
pub fn import(xml: &str, offices: &[Office], departments: &[Department], source: &str) -> Result<(Value, Value), ImportError> {
    let pages = parse_file(xml)?;
    let chart_index = pages
        .iter()
        .enumerate()
        .max_by_key(|(_, p)| p.cells.iter().filter(|c| c.vertex).count())
        .map(|(i, _)| i)
        .ok_or(ImportError::NoShapes)?;
    let mut roles: Vec<Role> = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        if i != chart_index {
            roles.extend(roles_of(page));
        }
    }
    let mut scene = build_scene(&pages[chart_index])?;
    let bound = bind_nodes(&mut scene, offices, departments, &roles);
    let definition = json!({
        "version": 1,
        "kind": "imported",
        "source": source.chars().take(300).collect::<String>(),
        "scene": {
            "width": scene.width,
            "height": scene.height,
            "nodes": bound.nodes,
            "edges": scene.edges,
            "legend": [],
        },
    });
    let summary = json!({
        "boxes": scene.nodes.iter().filter(|n| n.kind == "title").count(),
        "bound": bound.bound,
        "unbound": bound.unbound,
        "roles": roles.len(),
        "freeText": bound.free_text,
        "missing": bound.missing.iter().map(|m| json!({ "key": m.key, "title": m.title, "nodeIds": m.node_ids })).collect::<Vec<_>>(),
    });
    Ok((definition, summary))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic chart: one department column with a header (3 tiers), two functions, an external role and a holder with a name.
    fn fixture() -> String {
        fn cell(id: &str, parent: &str, value: &str, style: &str, x: f64, y: f64, w: f64, h: f64) -> String {
            format!(r#"<mxCell id="{id}" parent="{parent}" value="{value}" style="{style}" vertex="1"><mxGeometry x="{x}" y="{y}" width="{w}" height="{h}" as="geometry"/></mxCell>"#)
        }
        let blue = "fillColor=#1ba1e2;strokeColor=default;fontColor=#ffffff;fontStyle=1";
        let light = "fillColor=#dae8fc;strokeColor=default";
        let grey = "fillColor=#f5f5f5;strokeColor=default;fontColor=#333333";
        let orange = "fillColor=#f0a30a;strokeColor=default";
        let mut body = String::new();
        body.push_str(&cell("g1", "1", "", "group", 100.0, 100.0, 200.0, 60.0));
        body.push_str(&cell("h1", "g1", "Abteilung Alpha", blue, 0.0, 0.0, 200.0, 20.0));
        body.push_str(&cell("h2", "g1", "Abteilungskommandant", light, 0.0, 20.0, 200.0, 20.0));
        body.push_str(&cell("h3", "g1", "Max Muster", grey, 0.0, 40.0, 200.0, 20.0));
        body.push_str(&cell("s1", "1", "Schriftf&#252;hrer", blue, 110.0, 200.0, 180.0, 20.0));
        body.push_str(&cell("s2", "1", "Erika Beispiel", grey, 110.0, 220.0, 180.0, 20.0));
        body.push_str(&cell("f1", "1", "Abt. FB Logistik", blue, 110.0, 260.0, 180.0, 20.0));
        body.push_str(&cell("f2", "1", "", grey, 110.0, 280.0, 180.0, 20.0));
        body.push_str(&cell("c1", "1", "Stadt", orange, 400.0, 100.0, 150.0, 20.0));
        body.push_str(&cell("c2", "1", "Stadtrat", "fillColor=#fff2cc;strokeColor=default", 400.0, 120.0, 150.0, 20.0));
        body.push_str(&cell("c3", "1", "Frau Extern", grey, 400.0, 140.0, 150.0, 20.0));
        body.push_str(r#"<mxCell id="e1" parent="1" source="h1" target="s1" edge="1" style="edgeStyle=orthogonalEdgeStyle;strokeColor=light-dark(#9a244f, #af5119);strokeWidth=3;dashed=1;exitX=0.5;exitY=1;entryX=0.5;entryY=0"><mxGeometry relative="1" as="geometry"/></mxCell>"#);
        format!(r#"<mxfile><diagram name="Chart"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/>{body}</root></mxGraphModel></diagram>
        <diagram name="Roles"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/>
        {}{}</root></mxGraphModel></diagram></mxfile>"#,
            cell("r1", "1", "FB Logistik", "fillColor=#60a917", 0.0, 0.0, 250.0, 20.0),
            cell("r2", "1", "Kuemmert sich um Transport&lt;div&gt;Zweite Zeile&lt;/div&gt;", grey, 0.0, 20.0, 250.0, 40.0))
    }

    fn catalog() -> (Vec<Office>, Vec<Department>) {
        (
            vec![
                Office { key: "department-commander".into(), de: "Abteilungskommandant".into(), en: "Department commander".into(), active: true },
                Office { key: "secretary".into(), de: "Schriftführer".into(), en: "Secretary".into(), active: true },
            ],
            vec![Department { id: "11111111-1111-1111-1111-111111111111".into(), name: "Abteilung Alpha".into(), dept_type: "operational".into() }],
        )
    }

    #[test]
    fn imports_plain_xml_and_binds() {
        let (offices, departments) = catalog();
        let (definition, summary) = import(&fixture(), &offices, &departments, "synthetic.drawio").unwrap();
        let nodes = definition["scene"]["nodes"].as_array().unwrap();
        let find = |text: &str| nodes.iter().find(|n| n["text"]["de"] == text).unwrap();
        // Column assignment by the header: commander of department Alpha, secretary below the header (still in the column).
        assert_eq!(find("Abteilungskommandant")["binding"], json!({ "office": "department-commander", "departmentId": "11111111-1111-1111-1111-111111111111" }));
        assert_eq!(find("Schriftführer")["binding"]["office"], "secretary");
        // Missing function proposed, description taken from the roles page.
        assert_eq!(find("Abt. FB Logistik")["suggested"]["office"], "fb-logistik");
        assert_eq!(find("Abt. FB Logistik")["description"]["de"], "Kuemmert sich um Transport\nZweite Zeile");
        assert_eq!(summary["missing"][0]["key"], "fb-logistik");
        assert_eq!(summary["missing"][0]["title"], "FB Logistik");
        // Names of members are not taken over; the external role keeps its text.
        let text = definition.to_string();
        assert!(!text.contains("Max Muster") && !text.contains("Erika Beispiel"));
        assert!(text.contains("Frau Extern"));
        assert!(find("Stadtrat").get("binding").is_none());
        // Edge: colour from light-dark, dashed, orthogonal polyline from the bottom of the header to the top of the box.
        let edge = &definition["scene"]["edges"][0];
        assert_eq!(edge["color"], "#9a244f");
        assert_eq!(edge["dashed"], true);
        assert!(edge["points"].as_array().unwrap().len() >= 2);
    }

    #[test]
    fn reads_compressed_diagrams() {
        use base64::Engine;
        use flate2::write::DeflateEncoder;
        use flate2::Compression;
        use std::io::Write;
        let model = r#"<mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="a" parent="1" value="A &amp; B" vertex="1" style="fillColor=#abc"><mxGeometry x="0" y="0" width="40" height="20" as="geometry"/></mxCell></root></mxGraphModel>"#;
        let encoded: String = model.bytes().map(|b| if b.is_ascii_alphanumeric() || b == b' ' { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(encoded.as_bytes()).unwrap();
        let compressed = base64::engine::general_purpose::STANDARD.encode(encoder.finish().unwrap());
        let file = format!(r#"<mxfile><diagram name="x">{compressed}</diagram></mxfile>"#);
        let (definition, _) = import(&file, &[], &[], "c.drawio").unwrap();
        assert_eq!(definition["scene"]["nodes"][0]["text"]["de"], "A & B");
        assert_eq!(definition["scene"]["nodes"][0]["fill"], "#aabbcc");
    }

    #[test]
    fn refuses_hostile_input() {
        let entity = r#"<?xml version="1.0"?><!DOCTYPE mxfile [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><mxfile><diagram>&xxe;</diagram></mxfile>"#;
        assert_eq!(parse_file(entity).err(), Some(ImportError::ForbiddenDtd));
        assert_eq!(parse_file("<html><body/></html>").err(), Some(ImportError::NotMxGraph));
        assert_eq!(parse_file("not xml at all <<<").err(), Some(ImportError::InvalidFile));
        assert_eq!(parse_file(&" ".repeat(MAX_BYTES + 1)).err(), Some(ImportError::TooLarge));
        assert_eq!(parse_file(r#"<mxfile><diagram name="e"><mxGraphModel><root><mxCell id="0"/></root></mxGraphModel></diagram></mxfile>"#).err(), Some(ImportError::NoShapes));
        // Undefined entities are an error, not expanded.
        assert!(parse_file(r#"<mxfile><diagram name="e" x="&foo;"/></mxfile>"#).is_err());
        // Deeply nested.
        let deep = format!("{}{}", "<a>".repeat(200), "</a>".repeat(200));
        assert!(parse_file(&deep).is_err());
        // A compressed bomb is limited (deflate of zeros).
        use base64::Engine;
        use flate2::write::DeflateEncoder;
        use std::io::Write;
        let mut encoder = DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&vec![b'a'; 60 * 1024 * 1024]).unwrap();
        let bomb = base64::engine::general_purpose::STANDARD.encode(encoder.finish().unwrap());
        assert_eq!(parse_file(&format!("<mxfile><diagram>{bomb}</diagram></mxfile>")).err(), Some(ImportError::TooLarge));
    }

    #[test]
    fn normalises_text_colours_and_titles() {
        assert_eq!(plain_text("A<div>B &amp; C</div><br>D"), "A\nB & C\nD");
        assert_eq!(normalize_color(Some("light-dark(#ABC, #000)"), "x"), "#aabbcc");
        assert_eq!(normalize_color(Some("default"), "#111111"), "#111111");
        assert_eq!(normalize_color(Some("url(javascript:1)"), "#111111"), "#111111");
        assert_eq!(normalize_title("Abt. FB Geräte- und Fahrzeugwart"), "geraete und fahrzeugwart");
        assert_eq!(normalize_title("stellv. Abteilungskommandant"), "stv abteilungskommandant");
        assert_eq!(slug("FB Aus- und Fortbildung"), "fb-aus-und-fortbildung");
        assert_eq!(slug("Haustechnik & Infrastruktur"), "haustechnik-infrastruktur");
    }

    #[test]
    fn matches_departments() {
        let departments = vec![
            Department { id: "a".into(), name: "Abteilung Alpha".into(), dept_type: "operational".into() },
            Department { id: "ay".into(), name: "Jugendfeuerwehr Alpha".into(), dept_type: "youth".into() },
            Department { id: "b".into(), name: "Beta".into(), dept_type: "operational".into() },
        ];
        assert_eq!(match_department("Abteilung Alpha", &departments), Some("a".into()));
        assert_eq!(match_department("Abteilung Beta", &departments), Some("b".into()));
        assert_eq!(match_department("Jugendfeuerwehr", &departments), Some("ay".into()));
        assert_eq!(match_department("Abteilung Gamma", &departments), None);
    }

    #[test]
    fn rejects_attribute_floods_fast() {
        // 80k attributes on one element: refused by the per-element cap, not after a quadratic duplicate check.
        let attrs: String = (0..80_000).map(|i| format!(" a{i}=\"1\"")).collect();
        let started = std::time::Instant::now();
        let result = parse_file(&format!("<mxfile{attrs}><diagram/></mxfile>"));
        assert_eq!(result.err(), Some(ImportError::TooManyShapes));
        assert!(started.elapsed().as_millis() < 1000, "took {:?}", started.elapsed());
        // Many elements with a few attributes each: the total is capped too.
        let many: String = (0..30_000).map(|i| format!("<c a=\"{i}\" b=\"1\" d=\"2\"/>")).collect();
        let started = std::time::Instant::now();
        let _ = parse_file(&format!("<mxfile><diagram>{many}</diagram></mxfile>"));
        assert!(started.elapsed().as_millis() < 2000);
    }

    #[test]
    fn limits_pages_and_the_total_inflated_size() {
        use base64::Engine;
        use flate2::write::DeflateEncoder;
        use std::io::Write;
        let pages: String = (0..11).map(|_| "<diagram/>").collect();
        assert_eq!(parse_file(&format!("<mxfile>{pages}</mxfile>")).err(), Some(ImportError::TooManyShapes));
        // Five diagrams of 4.5 MB each stay under the single limit but exceed the total budget.
        let mut encoder = DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(b"<mxGraphModel><root/><!--").unwrap();
        encoder.write_all(&vec![b'a'; 4_500_000]).unwrap();
        encoder.write_all(b"--></mxGraphModel>").unwrap();
        let one = base64::engine::general_purpose::STANDARD.encode(encoder.finish().unwrap());
        let file = format!("<mxfile>{}</mxfile>", (0..5).map(|_| format!("<diagram>{one}</diagram>")).collect::<String>());
        assert_eq!(parse_file(&file).err(), Some(ImportError::TooLarge));
        // Comments and text count towards the content budget.
        let comments = format!("<mxfile>{}</mxfile>", "<!--xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-->".repeat(100_000));
        assert_eq!(parse_file(&comments).err(), Some(ImportError::TooLarge));
    }

    #[test]
    fn clamps_numbers_and_ignores_non_finite_values() {
        let cell = |id: &str, style: &str, x: &str, w: &str| {
            format!(r#"<mxCell id="{id}" parent="1" value="Box" style="fillColor=#ffffff;{style}" vertex="1"><mxGeometry x="{x}" y="1e300" width="{w}" height="20" as="geometry"/></mxCell>"#)
        };
        let xml = format!(
            r#"<mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/>{}{}<mxCell id="e" parent="1" source="a" target="b" edge="1" style="strokeWidth=inf;exitX=NaN;exitY=99;entryX=-50;entryY=1;exitDx=1e30"><mxGeometry relative="1" as="geometry"/></mxCell></root></mxGraphModel>"#,
            cell("a", "fontSize=NaN", "inf", "50"),
            cell("b", "fontSize=9999", "1e12", "1e12")
        );
        let (definition, _) = import(&xml, &[], &[], "n.drawio").unwrap();
        let nodes = definition["scene"]["nodes"].as_array().unwrap();
        for n in nodes {
            for key in ["x", "y", "w", "h"] {
                assert!(n[key].as_f64().unwrap().abs() <= 1_000_000.0, "{key} out of range");
            }
            assert!((6.0..=40.0).contains(&n["fontSize"].as_f64().unwrap()));
        }
        for e in definition["scene"]["edges"].as_array().unwrap() {
            assert!((0.5..=8.0).contains(&e["width"].as_f64().unwrap()));
            for p in e["points"].as_array().unwrap() {
                assert!(p[0].as_f64().unwrap().abs() <= 1_000_000.0 && p[1].as_f64().unwrap().abs() <= 1_000_000.0);
            }
        }
    }

    #[test]
    fn free_text_is_listed_for_review_and_ids_are_stable() {
        let (offices, departments) = catalog();
        let xml = fixture().replace(
            "</root></mxGraphModel></diagram>\n        <diagram name=\"Roles\">",
            r#"<mxCell id="free" parent="1" value="Frau Zufall" style="fillColor=#1ba1e2;fontColor=#ffffff" vertex="1"><mxGeometry x="600" y="300" width="100" height="20" as="geometry"/></mxCell></root></mxGraphModel></diagram>
        <diagram name="Roles">"#,
        );
        let (definition, summary) = import(&xml, &offices, &departments, "f.drawio").unwrap();
        let free: Vec<&str> = summary["freeText"].as_array().unwrap().iter().map(|f| f["text"].as_str().unwrap()).collect();
        // The unknown free text must be confirmed; headers, external roles and known functions are not listed.
        assert_eq!(free, vec!["Frau Zufall"]);
        let node = definition["scene"]["nodes"].as_array().unwrap().iter().find(|n| n["text"]["de"] == "Frau Zufall").unwrap();
        assert_eq!(node["review"], true);
    }

    #[test]
    fn ambiguous_names_stay_unbound_and_inactive_keys_are_taken() {
        let mut offices = vec![
            Office { key: "a-secretary".into(), de: "Schriftführer".into(), en: "Secretary".into(), active: true },
            Office { key: "b-secretary".into(), de: "Schriftführer".into(), en: "Clerk".into(), active: true },
            Office { key: "fb-logistik".into(), de: "alt".into(), en: "old".into(), active: false },
        ];
        let departments = vec![Department { id: "d1".into(), name: "Abteilung Alpha".into(), dept_type: "operational".into() }];
        let (definition, summary) = import(&fixture(), &offices, &departments, "x").unwrap();
        let nodes = definition["scene"]["nodes"].as_array().unwrap();
        let secretary = nodes.iter().find(|n| n["text"]["de"] == "Schriftführer").unwrap();
        assert!(secretary.get("binding").is_none());
        // The inactive entry holds the key `fb-logistik`: the proposal moves on.
        let logistics = summary["missing"].as_array().unwrap().iter().find(|m| m["title"] == "FB Logistik").unwrap();
        assert_eq!(logistics["key"], "fb-logistik-2");
        offices.clear();
        assert_eq!(slug("日本語"), slug("日本語"));
        assert!(slug("日本語").starts_with("office-"));
    }

    #[test]
    fn far_below_boxes_do_not_join_a_column() {
        let (offices, departments) = catalog();
        let xml = fixture().replace(
            "</root></mxGraphModel></diagram>\n        <diagram name=\"Roles\">",
            r#"<mxCell id="far1" parent="1" value="Schriftführer" style="fillColor=#1ba1e2" vertex="1"><mxGeometry x="110" y="2000" width="180" height="20" as="geometry"/></mxCell><mxCell id="far2" parent="1" value="" style="fillColor=#f5f5f5" vertex="1"><mxGeometry x="110" y="2020" width="180" height="20" as="geometry"/></mxCell></root></mxGraphModel></diagram>
        <diagram name="Roles">"#,
        );
        let (definition, _) = import(&xml, &offices, &departments, "f").unwrap();
        let nodes = definition["scene"]["nodes"].as_array().unwrap();
        let far = nodes.iter().filter(|n| n["text"]["de"] == "Schriftführer").max_by(|a, b| a["y"].as_f64().partial_cmp(&b["y"].as_f64()).unwrap()).unwrap();
        // Far below the column: brigade-wide (no department), not the column's department.
        assert_eq!(far["binding"], json!({ "office": "secretary", "departmentId": null }));
    }

    /// The deputy of each area (green / red Sachgebiet) is its own office: same title, two areas, two bindings.
    #[test]
    fn a_function_in_two_areas_becomes_one_office_per_area() {
        fn cell(id: &str, value: &str, style: &str, x: f64, y: f64) -> String {
            format!(r#"<mxCell id="{id}" parent="1" value="{value}" style="{style}" vertex="1"><mxGeometry x="{x}" y="{y}" width="200" height="20" as="geometry"/></mxCell>"#)
        }
        let grey = "fillColor=#f5f5f5;strokeColor=default";
        let mut body = String::new();
        // Green area at x=0, red area (with the typo "Schgebiet" of the real file) at x=300.
        body.push_str(&cell("a1", "Sachgebiet Technik &amp; Ausr&#252;stung", "fillColor=#60a917;fontColor=#ffffff", 0.0, 0.0));
        body.push_str(&cell("a2", "stellv. Kommandant", "fillColor=#d5e8d4", 0.0, 20.0));
        body.push_str(&cell("a3", "", grey, 0.0, 40.0));
        body.push_str(&cell("b1", "Schgebiet Einsatzbetrieb &amp; Ausbildung", "fillColor=#a20025;fontColor=#ffffff", 300.0, 0.0));
        body.push_str(&cell("b2", "stellv. Kommandant", "fillColor=#f8cecc", 300.0, 20.0));
        body.push_str(&cell("b3", "", grey, 300.0, 40.0));
        let xml = format!(r#"<mxfile><diagram name="Chart"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/>{body}</root></mxGraphModel></diagram></mxfile>"#);
        let offices = vec![Office { key: "deputy-commander".into(), de: "Stv. Kommandant".into(), en: "Deputy commander".into(), active: true }];
        let (definition, summary) = import(&xml, &offices, &[], "areas.drawio").unwrap();
        let deputies: Vec<&Value> = definition["scene"]["nodes"].as_array().unwrap().iter().filter(|n| n["text"]["de"] == "stellv. Kommandant").collect();
        assert_eq!(deputies.len(), 2);
        let keys: Vec<&str> = deputies.iter().map(|n| n["suggested"]["office"].as_str().unwrap()).collect();
        assert_eq!(keys, vec!["deputy-commander-technik-ausruestung", "deputy-commander-einsatzbetrieb-ausbildung"]);
        assert!(deputies.iter().all(|n| n.get("binding").is_none()), "the shared generic office must not be bound twice");
        let titles: Vec<&str> = summary["missing"].as_array().unwrap().iter().map(|m| m["title"].as_str().unwrap()).collect();
        assert_eq!(titles, vec!["stellv. Kommandant (Technik & Ausrüstung)", "stellv. Kommandant (Einsatzbetrieb & Ausbildung)"]);

        // After the offices exist (named like the proposal), a new import binds each deputy to its own office.
        let mut known = offices.clone();
        known.push(Office { key: "deputy-commander-technik-ausruestung".into(), de: "stellv. Kommandant (Technik & Ausrüstung)".into(), en: "x".into(), active: true });
        known.push(Office { key: "deputy-commander-einsatzbetrieb-ausbildung".into(), de: "stellv. Kommandant (Einsatzbetrieb & Ausbildung)".into(), en: "y".into(), active: true });
        let (definition, _) = import(&xml, &known, &[], "areas.drawio").unwrap();
        let bound: Vec<&str> = definition["scene"]["nodes"].as_array().unwrap().iter().filter(|n| n["text"]["de"] == "stellv. Kommandant").map(|n| n["binding"]["office"].as_str().unwrap()).collect();
        assert_eq!(bound, vec!["deputy-commander-technik-ausruestung", "deputy-commander-einsatzbetrieb-ausbildung"]);

        // A function in only one area keeps the generic office.
        let single = xml.replace("stellv. Kommandant", "stellv. Kommandant").replacen(r#"value="Schgebiet Einsatzbetrieb &amp; Ausbildung""#, r#"value="Schgebiet Einsatzbetrieb &amp; Ausbildung""#, 1);
        let one_area = single.replace(r#"id="b2" parent="1" value="stellv. Kommandant""#, r#"id="b2" parent="1" value="Schriftf&#252;hrer""#);
        let (definition, _) = import(&one_area, &offices, &[], "x").unwrap();
        let node = definition["scene"]["nodes"].as_array().unwrap().iter().find(|n| n["text"]["de"] == "stellv. Kommandant").unwrap();
        assert_eq!(node["binding"]["office"], "deputy-commander");
    }

    #[test]
    fn a_stray_angle_bracket_is_text() {
        assert_eq!(plain_text("a < b and <b>bold</b>"), "a < b and bold");
        assert_eq!(plain_text("x <"), "x <");
    }

    /// Local check against a real file (not part of the normal run): `ORGCHART_REAL_FILE=<file> ORGCHART_OUT=<json>
    /// cargo test real_file -- --ignored --nocapture`. Prints counts only, never names.
    #[test]
    #[ignore]
    fn real_file() {
        let Ok(path) = std::env::var("ORGCHART_REAL_FILE") else { return };
        let xml = std::fs::read_to_string(path).unwrap();
        let template: Vec<Value> = serde_json::from_str(include_str!("bw_catalog_template.json")).unwrap();
        let offices: Vec<Office> = template
            .iter()
            .filter(|e| e["kind"] == "office")
            .map(|e| Office { key: e["key"].as_str().unwrap().into(), de: e["name"]["de"].as_str().unwrap().into(), en: e["name"]["en"].as_str().unwrap().into(), active: true })
            .collect();
        let departments: Vec<Department> = ["Erbach", "Dellmensingen", "Ringingen", "Bach", "Donaurieden", "Ersingen"]
            .iter()
            .enumerate()
            .map(|(i, n)| Department { id: format!("d{i}"), name: format!("Abteilung {n}"), dept_type: "operational".into() })
            .chain(std::iter::once(Department { id: "jf".into(), name: "Jugendfeuerwehr".into(), dept_type: "youth".into() }))
            .collect();
        let (definition, summary) = import(&xml, &offices, &departments, "real.drawio").unwrap();
        println!("SUMMARY {}", serde_json::to_string(&summary).unwrap());
        println!("NODES {} EDGES {}", definition["scene"]["nodes"].as_array().unwrap().len(), definition["scene"]["edges"].as_array().unwrap().len());
        if let Ok(out) = std::env::var("ORGCHART_OUT") {
            std::fs::write(out, serde_json::to_string(&definition).unwrap()).unwrap();
        }
    }
}
