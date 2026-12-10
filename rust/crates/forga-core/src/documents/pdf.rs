//! Minimal A4 letter PDF with Helvetica (WinAnsi). Covers German umlauts used in privacy letters.

use std::io::Write;

/// One content block of a letter (Nest pdfmake content, simplified).
#[derive(Debug, Clone)]
pub enum Block {
    Title(String),
    Heading(String),
    Paragraph(String),
    BoldParagraph(String),
    Small(String),
    Warning(String),
    Right(String),
    Lines(Vec<String>),
    Bullets(Vec<String>),
    KeyValue(Vec<(String, String)>),
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Spacer(f32),
}

pub struct LetterOptions {
    pub title: String,
    pub brigade: String,
    pub language: String,
    pub date_label: String,
    pub blocks: Vec<Block>,
    /// Optional embedded file attachments (Nest pdfmake `files`); empty = none.
    pub attachments: Vec<PdfAttachment>,
}

/// A file embedded in the PDF (e.g. machine-readable JSON of an access report).
pub struct PdfAttachment {
    pub file_name: String,
    pub description: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// One certificate page (Nest `Certificate` / `renderCertificatesPdf`).
#[derive(Debug, Clone)]
pub struct Certificate {
    pub heading: String,
    pub name: String,
    pub text: String,
    pub place_and_date: String,
    pub signer: String,
}

/// Options for a serial certificate PDF (honors, promotions).
pub struct CertificatesOptions {
    pub title: String,
    pub brigade: String,
    pub certificates: Vec<Certificate>,
}

const PAGE_W: f32 = 595.28;
const PAGE_H: f32 = 841.89;
const MARGIN_X: f32 = 56.0;
const MARGIN_TOP: f32 = 90.0;
const MARGIN_BOTTOM: f32 = 62.0;
const CONTENT_W: f32 = PAGE_W - 2.0 * MARGIN_X;
/// Certificate pages use Nest's ~70pt margins.
const CERT_MARGIN: f32 = 70.0;
const CERT_CONTENT_W: f32 = PAGE_W - 2.0 * CERT_MARGIN;

/// Certificates as a serial PDF, one page each (Nest `renderCertificatesPdf`). Layout is pragmatic.
pub fn render_certificates_pdf(opts: &CertificatesOptions) -> Vec<u8> {
    let mut pages: Vec<Vec<DrawOp>> = Vec::new();
    for cert in &opts.certificates {
        let mut ops = Vec::new();
        let mut y = PAGE_H - CERT_MARGIN;
        // Brigade name, centred, service red.
        let brigade = if opts.brigade.is_empty() {
            "f.orga"
        } else {
            opts.brigade.as_str()
        };
        draw_centered(&mut ops, brigade, 14.0, true, SERVICE_RED, &mut y, CERT_CONTENT_W);
        y -= 60.0;
        // Heading (e.g. URKUNDE).
        let heading = cert.heading.to_uppercase();
        draw_centered(&mut ops, &heading, 28.0, true, SERVICE_RED, &mut y, CERT_CONTENT_W);
        y -= 50.0;
        draw_centered(&mut ops, &cert.name, 22.0, true, TEXT, &mut y, CERT_CONTENT_W);
        y -= 24.0;
        for line in wrap(&cert.text, 14.0, CERT_CONTENT_W) {
            draw_centered_line(&mut ops, &line, 14.0, false, TEXT, y, CERT_CONTENT_W);
            y -= 14.0 * 1.4;
        }
        y -= 120.0;
        draw_text(&mut ops, &cert.place_and_date, 11.0, false, TEXT, CERT_MARGIN, y);
        y -= 50.0;
        ops.push(DrawOp::Rect {
            x: CERT_MARGIN,
            y,
            w: 200.0,
            h: 0.5,
            fill: TEXT,
        });
        y -= 14.0;
        draw_text(&mut ops, &cert.signer, 10.0, false, TEXT, CERT_MARGIN, y);
        pages.push(ops);
    }
    if pages.is_empty() {
        pages.push(Vec::new());
    }
    encode_pdf(&opts.title, &pages, &[])
}

fn draw_centered(
    ops: &mut Vec<DrawOp>,
    text: &str,
    size: f32,
    bold: bool,
    color: (f32, f32, f32),
    y: &mut f32,
    width: f32,
) {
    for line in wrap(text, size, width) {
        draw_centered_line(ops, &line, size, bold, color, *y, width);
        *y -= size * 1.25;
    }
}

fn draw_centered_line(
    ops: &mut Vec<DrawOp>,
    text: &str,
    size: f32,
    bold: bool,
    color: (f32, f32, f32),
    y: f32,
    width: f32,
) {
    let w = text_width(text, size);
    let x = CERT_MARGIN + ((width - w) / 2.0).max(0.0);
    draw_text(ops, text, size, bold, color, x, y);
}

/// Brigade-style letter PDF: header with title, body blocks, footer with page numbers.
pub fn render_letter_pdf(opts: &LetterOptions) -> Vec<u8> {
    let mut pages: Vec<Vec<DrawOp>> = Vec::new();
    let mut ops = Vec::new();
    let mut y = PAGE_H - MARGIN_TOP;
    write_header(&mut ops, opts, &mut y);

    for (block_index, block) in opts.blocks.iter().enumerate() {
        // A heading never stays alone at the bottom of a page: it needs room for what follows it.
        let keep_with_next = match (block, opts.blocks.get(block_index + 1)) {
            (Block::Title(_) | Block::Heading(_), Some(next)) => block_min_height(next).max(24.0) + 6.0,
            _ => 0.0,
        };
        ensure_space(&mut pages, &mut ops, &mut y, opts, block_min_height(block) + keep_with_next);
        match block {
            Block::Title(text) => {
                y -= 4.0;
                draw_wrapped_paged(&mut pages, &mut ops, &mut y, opts, text, 14.0, true, SERVICE_RED, MARGIN_X, CONTENT_W);
                y -= 8.0;
            }
            Block::Heading(text) => {
                y -= 6.0;
                draw_wrapped_paged(&mut pages, &mut ops, &mut y, opts, text, 10.0, true, SERVICE_RED, MARGIN_X, CONTENT_W);
                y -= 4.0;
            }
            Block::Paragraph(text) => {
                draw_wrapped_paged(&mut pages, &mut ops, &mut y, opts, text, 10.0, false, TEXT, MARGIN_X, CONTENT_W);
                y -= 6.0;
            }
            Block::BoldParagraph(text) => {
                draw_wrapped_paged(&mut pages, &mut ops, &mut y, opts, text, 10.0, true, TEXT, MARGIN_X, CONTENT_W);
                y -= 6.0;
            }
            Block::Small(text) => {
                draw_wrapped_paged(&mut pages, &mut ops, &mut y, opts, text, 8.0, false, META, MARGIN_X, CONTENT_W);
                y -= 4.0;
            }
            Block::Warning(text) => {
                draw_wrapped_paged(&mut pages, &mut ops, &mut y, opts, text, 10.0, true, WARNING, MARGIN_X, CONTENT_W);
                y -= 6.0;
            }
            Block::Right(text) => {
                let lines = wrap(text, 10.0, CONTENT_W);
                for line in &lines {
                    ensure_space(&mut pages, &mut ops, &mut y, opts, 12.0);
                    let w = text_width(line, 10.0);
                    draw_text(&mut ops, line, 10.0, false, TEXT, PAGE_W - MARGIN_X - w, y);
                    y -= 12.0;
                }
                y -= 4.0;
            }
            Block::Lines(lines) => {
                for line in lines {
                    if line.is_empty() {
                        y -= 6.0;
                        continue;
                    }
                    draw_wrapped_paged(&mut pages, &mut ops, &mut y, opts, line, 10.0, false, TEXT, MARGIN_X, CONTENT_W);
                }
                y -= 10.0;
            }
            Block::Bullets(items) => {
                for item in items {
                    let item_lines = wrap(item, 10.0, CONTENT_W - 12.0).len().max(1) as f32;
                    ensure_space(&mut pages, &mut ops, &mut y, opts, item_lines * 12.5);
                    draw_text(&mut ops, "•", 10.0, false, TEXT, MARGIN_X, y);
                    let mut yy = y;
                    draw_wrapped(&mut ops, item, 10.0, false, TEXT, MARGIN_X + 12.0, &mut yy, CONTENT_W - 12.0);
                    y = yy - 2.0;
                }
                y -= 4.0;
            }
            Block::KeyValue(rows) => {
                let label_w = 140.0;
                for (label, value) in rows {
                    let row_lines = wrap(label, 9.0, label_w - 4.0)
                        .len()
                        .max(wrap(value, 9.0, CONTENT_W - label_w).len())
                        .max(1) as f32;
                    ensure_space(&mut pages, &mut ops, &mut y, opts, row_lines * 11.25 + 4.0);
                    let start_y = y;
                    draw_wrapped(&mut ops, label, 9.0, true, TEXT, MARGIN_X, &mut y, label_w - 4.0);
                    let mut value_y = start_y;
                    draw_wrapped(
                        &mut ops,
                        value,
                        9.0,
                        false,
                        TEXT,
                        MARGIN_X + label_w,
                        &mut value_y,
                        CONTENT_W - label_w,
                    );
                    y = y.min(value_y) - 4.0;
                }
                y -= 4.0;
            }
            Block::Table { headers, rows } => {
                const HEAD_SIZE: f32 = 8.0;
                const BODY_SIZE: f32 = 8.5;
                let cols = headers.len().max(1);
                let widths = table_column_widths(headers, rows, CONTENT_W);
                // Header cells wrap inside their column; the bar is as high as the tallest header.
                let header_lines: Vec<Vec<String>> = headers
                    .iter()
                    .enumerate()
                    .map(|(i, h)| wrap(&h.to_uppercase(), HEAD_SIZE, widths[i] - 4.0))
                    .collect();
                let header_rows = header_lines.iter().map(Vec::len).max().unwrap_or(1) as f32;
                let header_h = header_rows * HEAD_SIZE * 1.25 + 6.0;
                // The header needs room for at least two rows, so a table never starts with a header alone and
                // never continues with a single row on the new page.
                let row_heights: Vec<f32> = rows
                    .iter()
                    .map(|row| {
                        let lines = row
                            .iter()
                            .take(cols)
                            .enumerate()
                            .map(|(i, cell)| wrap(cell, BODY_SIZE, widths[i] - 4.0).len())
                            .max()
                            .unwrap_or(1)
                            .max(1) as f32;
                        lines * BODY_SIZE * 1.25 + 4.0
                    })
                    .collect();
                let first_rows: f32 = row_heights.iter().take(2).sum();
                ensure_space(&mut pages, &mut ops, &mut y, opts, header_h + 2.0 + first_rows);
                draw_table_header(&mut ops, &mut y, &header_lines, &widths, header_h, HEAD_SIZE);
                let limit = MARGIN_BOTTOM + 20.0;
                let mut rows_on_page = 0usize;
                for (row_i, row) in rows.iter().enumerate() {
                    let row_h = row_heights[row_i];
                    let fits = y - row_h >= limit;
                    // Do not leave the last row alone on the next page: the row before it moves along.
                    let widow = row_i + 2 == rows.len() && rows_on_page > 0 && y - row_h - row_heights[row_i + 1] < limit;
                    if !fits || widow {
                        pages.push(std::mem::take(&mut ops));
                        y = PAGE_H - MARGIN_TOP;
                        write_header(&mut ops, opts, &mut y);
                        // The header of the table repeats on every page.
                        draw_table_header(&mut ops, &mut y, &header_lines, &widths, header_h, HEAD_SIZE);
                        rows_on_page = 0;
                    }
                    let cells: Vec<Vec<String>> = row
                        .iter()
                        .take(cols)
                        .enumerate()
                        .map(|(i, cell)| wrap(cell, BODY_SIZE, widths[i] - 4.0))
                        .collect();
                    if row_i % 2 == 1 {
                        ops.push(DrawOp::Rect {
                            x: MARGIN_X,
                            y: y - row_h,
                            w: CONTENT_W,
                            h: row_h,
                            fill: ALT_ROW,
                        });
                    }
                    let mut x = MARGIN_X;
                    for (i, cell_lines) in cells.iter().enumerate() {
                        let mut line_y = y - 2.0 - BODY_SIZE * 0.8;
                        for line in cell_lines {
                            draw_text(&mut ops, line, BODY_SIZE, false, TEXT, x + 2.0, line_y);
                            line_y -= BODY_SIZE * 1.25;
                        }
                        x += widths[i];
                    }
                    y -= row_h;
                    rows_on_page += 1;
                }
                y -= 6.0;
            }
            Block::Spacer(h) => y -= *h,
        }
    }

    pages.push(ops);
    let page_count = pages.len();
    for (index, page_ops) in pages.iter_mut().enumerate() {
        write_footer(page_ops, opts, index + 1, page_count);
    }
    encode_pdf(&opts.title, &pages, &opts.attachments)
}

const SERVICE_RED: (f32, f32, f32) = (0.549, 0.114, 0.094); // #8C1D18
const TEXT: (f32, f32, f32) = (0.133, 0.133, 0.133);
const META: (f32, f32, f32) = (0.349, 0.349, 0.349);
const WARNING: (f32, f32, f32) = (0.420, 0.294, 0.0);
const ALT_ROW: (f32, f32, f32) = (0.984, 0.969, 0.965);

enum DrawOp {
    Text {
        x: f32,
        y: f32,
        size: f32,
        bold: bool,
        color: (f32, f32, f32),
        text: String,
    },
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        fill: (f32, f32, f32),
    },
}

/// The coloured header bar of a table with its wrapped captions; `y` ends below the bar.
fn draw_table_header(ops: &mut Vec<DrawOp>, y: &mut f32, header_lines: &[Vec<String>], widths: &[f32], header_h: f32, size: f32) {
    // Rectangles are given by their lower left corner; the bar hangs below `y`.
    ops.push(DrawOp::Rect { x: MARGIN_X, y: *y - header_h, w: CONTENT_W, h: header_h, fill: SERVICE_RED });
    let mut x = MARGIN_X;
    for (i, lines) in header_lines.iter().enumerate() {
        let mut line_y = *y - 3.0 - size * 0.8;
        for line in lines {
            draw_text(ops, line, size, true, (1.0, 1.0, 1.0), x + 2.0, line_y);
            line_y -= size * 1.25;
        }
        x += widths[i];
    }
    *y -= header_h + 2.0;
}

fn write_header(ops: &mut Vec<DrawOp>, opts: &LetterOptions, y: &mut f32) {
    let brigade = if opts.brigade.is_empty() { "f.orga" } else { opts.brigade.as_str() };
    draw_text(ops, brigade, 9.0, true, SERVICE_RED, MARGIN_X, *y);
    let title = if opts.title.chars().count() > 60 {
        format!("{}…", opts.title.chars().take(59).collect::<String>())
    } else {
        opts.title.clone()
    };
    let tw = text_width(&title, 9.0);
    draw_text(ops, &title, 9.0, false, META, PAGE_W - MARGIN_X - tw, *y);
    *y -= 14.0;
    ops.push(DrawOp::Rect {
        x: MARGIN_X,
        y: *y,
        w: CONTENT_W,
        h: 0.8,
        fill: SERVICE_RED,
    });
    *y -= 16.0;
}

fn write_footer(ops: &mut Vec<DrawOp>, opts: &LetterOptions, page: usize, pages: usize) {
    let y = 36.0;
    ops.push(DrawOp::Rect {
        x: MARGIN_X,
        y: y + 10.0,
        w: CONTENT_W,
        h: 0.6,
        fill: META,
    });
    let left = if opts.brigade.is_empty() {
        opts.date_label.clone()
    } else {
        format!("{} · {}", opts.brigade, opts.date_label)
    };
    draw_text(ops, &left, 8.0, false, META, MARGIN_X, y);
    let right = if opts.language == "en" {
        format!("Page {page} of {pages}")
    } else {
        format!("Seite {page} von {pages}")
    };
    let rw = text_width(&right, 8.0);
    draw_text(ops, &right, 8.0, false, META, PAGE_W - MARGIN_X - rw, y);
}

fn ensure_space(
    pages: &mut Vec<Vec<DrawOp>>,
    ops: &mut Vec<DrawOp>,
    y: &mut f32,
    opts: &LetterOptions,
    need: f32,
) {
    if *y - need < MARGIN_BOTTOM + 20.0 {
        pages.push(std::mem::take(ops));
        *y = PAGE_H - MARGIN_TOP;
        write_header(ops, opts, y);
    }
}

fn block_min_height(block: &Block) -> f32 {
    match block {
        Block::Spacer(h) => *h,
        // Header bar and the first rows (see the table block): about this much.
        Block::Table { rows, .. } => 30.0 + 14.0 * rows.len().min(2) as f32,
        Block::Lines(lines) => 12.0 * lines.len().max(1) as f32,
        _ => 16.0,
    }
}

/// Wrapped text that continues on the next page when it reaches the bottom margin, line by line.
#[allow(clippy::too_many_arguments)]
fn draw_wrapped_paged(
    pages: &mut Vec<Vec<DrawOp>>,
    ops: &mut Vec<DrawOp>,
    y: &mut f32,
    opts: &LetterOptions,
    text: &str,
    size: f32,
    bold: bool,
    color: (f32, f32, f32),
    x: f32,
    width: f32,
) {
    for line in wrap(text, size, width) {
        ensure_space(pages, ops, y, opts, size * 1.25);
        draw_text(ops, &line, size, bold, color, x, *y);
        *y -= size * 1.25;
    }
}

fn draw_wrapped(
    ops: &mut Vec<DrawOp>,
    text: &str,
    size: f32,
    bold: bool,
    color: (f32, f32, f32),
    x: f32,
    y: &mut f32,
    width: f32,
) {
    for line in wrap(text, size, width) {
        draw_text(ops, &line, size, bold, color, x, *y);
        *y -= size * 1.25;
    }
}

fn draw_text(
    ops: &mut Vec<DrawOp>,
    text: &str,
    size: f32,
    bold: bool,
    color: (f32, f32, f32),
    x: f32,
    y: f32,
) {
    if text.is_empty() {
        return;
    }
    ops.push(DrawOp::Text {
        x,
        y,
        size,
        bold,
        color,
        text: text.to_string(),
    });
}

fn wrap(text: &str, size: f32, width: f32) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in paragraph.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if text_width(&candidate, size) <= width {
                current = candidate;
                continue;
            }
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
            }
            // A word wider than the column is broken by characters instead of running over the next column.
            let mut piece = String::new();
            for ch in word.chars() {
                let mut next = piece.clone();
                next.push(ch);
                if text_width(&next, size) > width && !piece.is_empty() {
                    lines.push(std::mem::take(&mut piece));
                }
                piece.push(ch);
            }
            current = piece;
        }
        if !current.is_empty() || paragraph.chars().all(char::is_whitespace) {
            lines.push(current);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Column widths of a table: every column is at least as wide as its longest header word (bold, so a header never runs
/// into the next column) and the remaining width is shared in proportion to the content of the column.
fn table_column_widths(headers: &[String], rows: &[Vec<String>], total: f32) -> Vec<f32> {
    let cols = headers.len().max(1);
    let min_w: Vec<f32> = (0..cols)
        .map(|i| {
            let longest_word = headers
                .get(i)
                .map(|h| h.to_uppercase().split_whitespace().map(|w| text_width(w, 8.0)).fold(0.0_f32, f32::max))
                .unwrap_or(0.0);
            longest_word * 1.15 + 6.0
        })
        .collect();
    let weights: Vec<f32> = (0..cols)
        .map(|i| {
            let longest_cell = rows
                .iter()
                .filter_map(|row| row.get(i))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0);
            let header_len = headers.get(i).map(|h| h.chars().count()).unwrap_or(0);
            longest_cell.max(header_len).clamp(3, 40) as f32
        })
        .collect();
    let min_sum: f32 = min_w.iter().sum();
    if min_sum >= total {
        return min_w.iter().map(|w| w * total / min_sum).collect();
    }
    let weight_sum: f32 = weights.iter().sum();
    let spare = total - min_sum;
    (0..cols).map(|i| min_w[i] + spare * weights[i] / weight_sum).collect()
}

fn text_width(text: &str, size: f32) -> f32 {
    // Approximate Helvetica average glyph width.
    text.chars().count() as f32 * size * 0.50
}

fn encode_pdf(title: &str, pages: &[Vec<DrawOp>], attachments: &[PdfAttachment]) -> Vec<u8> {
    // Object layout: 1 Catalog, 2 Pages, then Page/Content pairs, fonts, Info, then optional
    // EmbeddedFile + Filespec pairs, Names, EFNames tree.
    let page_obj_start = 3;
    let font_regular_id = page_obj_start + pages.len() * 2;
    let font_bold_id = font_regular_id + 1;
    let info_id = font_bold_id + 1;
    let first_attach_id = info_id + 1;

    let mut filespec_ids = Vec::new();
    let mut attach_objects: Vec<Vec<u8>> = Vec::new();
    for (i, att) in attachments.iter().enumerate() {
        let embed_id = first_attach_id + i * 2;
        let filespec_id = embed_id + 1;
        filespec_ids.push(filespec_id);
        let mime_name = att.mime.replace('/', "#2F");
        attach_objects.push(
            [
                format!("<< /Type /EmbeddedFile /Subtype /{mime_name} /Length {} >>\nstream\n", att.bytes.len()).into_bytes(),
                att.bytes.clone(),
                b"\nendstream".to_vec(),
            ]
            .concat(),
        );
        attach_objects.push(
            format!(
                "<< /Type /Filespec /F ({name}) /UF ({name}) /Desc ({desc}) \
                 /EF << /F {embed_id} 0 R /UF {embed_id} 0 R >> /AFRelationship /Data >>",
                name = pdf_escape(&att.file_name),
                desc = pdf_escape(&att.description),
            )
            .into_bytes(),
        );
    }

    let names_id = if attachments.is_empty() {
        None
    } else {
        Some(first_attach_id + attachments.len() * 2)
    };
    let ef_names_id = names_id.map(|n| n + 1);

    let catalog = if let (Some(names), Some(_)) = (names_id, ef_names_id) {
        let af = filespec_ids
            .iter()
            .map(|id| format!("{id} 0 R"))
            .collect::<Vec<_>>()
            .join(" ");
        format!("<< /Type /Catalog /Pages 2 0 R /Names {names} 0 R /AF [{af}] >>").into_bytes()
    } else {
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()
    };

    let mut objects: Vec<Vec<u8>> = Vec::new();
    objects.push(catalog);

    let mut kids = String::from("[");
    for i in 0..pages.len() {
        kids.push_str(&format!("{} 0 R ", page_obj_start + i * 2));
    }
    kids.push(']');
    objects.push(format!("<< /Type /Pages /Kids {kids} /Count {} >>", pages.len()).into_bytes());

    for (i, ops) in pages.iter().enumerate() {
        let content_id = page_obj_start + i * 2 + 1;
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {PAGE_W} {PAGE_H}] \
                 /Contents {content_id} 0 R \
                 /Resources << /Font << /F1 {font_regular_id} 0 R /F2 {font_bold_id} 0 R >> >> >>"
            )
            .into_bytes(),
        );
        let stream = content_stream(ops);
        objects.push(
            format!(
                "<< /Length {} >>\nstream\n{}\nendstream",
                stream.len(),
                stream
            )
            .into_bytes(),
        );
    }

    objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec());
    objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>".to_vec());
    let escaped_title = pdf_escape(title);
    objects.push(
        format!("<< /Title ({escaped_title}) /Creator (f.orga) /Producer (f.orga) >>").into_bytes(),
    );
    objects.extend(attach_objects);

    if let (Some(names), Some(ef_names)) = (names_id, ef_names_id) {
        let _ = names;
        objects.push(format!("<< /EmbeddedFiles {ef_names} 0 R >>").into_bytes());
        let mut names_arr = String::from("[");
        for (i, att) in attachments.iter().enumerate() {
            names_arr.push_str(&format!("({}) {} 0 R ", pdf_escape(&att.file_name), filespec_ids[i]));
        }
        names_arr.push(']');
        objects.push(format!("<< /Names {names_arr} >>").into_bytes());
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
    let mut offsets = vec![0usize];
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(out.len());
        let _ = write!(out, "{} 0 obj\n", i + 1);
        out.extend_from_slice(obj);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    let _ = write!(out, "xref\n0 {}\n", objects.len() + 1);
    out.extend_from_slice(b"0000000000 65535 f \n");
    for off in offsets.iter().skip(1) {
        let _ = write!(out, "{off:010} 00000 n \n");
    }
    let _ = write!(
        out,
        "trailer\n<< /Size {} /Root 1 0 R /Info {info_id} 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    );
    out
}

fn content_stream(ops: &[DrawOp]) -> String {
    let mut s = String::new();
    for op in ops {
        match op {
            DrawOp::Rect { x, y, w, h, fill } => {
                s.push_str(&format!(
                    "{:.3} {:.3} {:.3} rg {:.2} {:.2} {:.2} {:.2} re f\n",
                    fill.0, fill.1, fill.2, x, y, w, h
                ));
            }
            DrawOp::Text {
                x,
                y,
                size,
                bold,
                color,
                text,
            } => {
                let font = if *bold { "F2" } else { "F1" };
                s.push_str(&format!(
                    "BT /{font} {size:.1} Tf {:.3} {:.3} {:.3} rg {:.2} {:.2} Td ({}) Tj ET\n",
                    color.0,
                    color.1,
                    color.2,
                    x,
                    y,
                    pdf_escape(text)
                ));
            }
        }
    }
    s
}

fn pdf_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match win_ansi(ch) {
            Some(b) => match b {
                b'\\' | b'(' | b')' => {
                    out.push('\\');
                    out.push(b as char);
                }
                b'\r' | b'\n' => out.push(' '),
                _ if b >= 0x20 && b < 0x7F => out.push(b as char),
                _ => out.push_str(&format!("\\{b:03o}")),
            },
            None => out.push('?'),
        }
    }
    out
}

fn win_ansi(ch: char) -> Option<u8> {
    match ch {
        '\u{0000}'..='\u{007F}' => Some(ch as u8),
        '€' => Some(0x80),
        '‚' => Some(0x82),
        'ƒ' => Some(0x83),
        '„' => Some(0x84),
        '…' => Some(0x85),
        '†' => Some(0x86),
        '‡' => Some(0x87),
        'ˆ' => Some(0x88),
        '‰' => Some(0x89),
        'Š' => Some(0x8A),
        '‹' => Some(0x8B),
        'Œ' => Some(0x8C),
        'Ž' => Some(0x8E),
        '‘' => Some(0x91),
        '’' => Some(0x92),
        '“' => Some(0x93),
        '”' => Some(0x94),
        '•' => Some(0x95),
        '–' => Some(0x96),
        '—' => Some(0x97),
        '˜' => Some(0x98),
        '™' => Some(0x99),
        'š' => Some(0x9A),
        '›' => Some(0x9B),
        'œ' => Some(0x9C),
        'ž' => Some(0x9E),
        'Ÿ' => Some(0x9F),
        '\u{00A0}'..='\u{00FF}' => Some(ch as u8),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certificates_start_with_pdf_header() {
        let bytes = render_certificates_pdf(&CertificatesOptions {
            title: "Urkunden Ehrungen".into(),
            brigade: "Feuerwehr Test".into(),
            certificates: vec![Certificate {
                heading: "Urkunde".into(),
                name: "Max Mustermann".into(),
                text: "wird ausgezeichnet mit\nEhrennadel".into(),
                place_and_date: "Musterstadt, den 01.12.2026".into(),
                signer: "Kommandant".into(),
            }],
        });
        assert!(bytes.starts_with(b"%PDF-1.4"));
        assert!(bytes.windows(5).any(|w| w == b"%%EOF"));
    }

    #[test]
    fn table_columns_fit_their_headers_and_the_page() {
        let headers: Vec<String> = ["Name", "Fahrzeug / Bereitschaft", "Funktion", "Von", "Bis", "Std.", "AS"]
            .iter()
            .map(|h| h.to_string())
            .collect();
        let rows = vec![vec![
            "Stenzhorn, Jasmin".to_string(),
            "Bereitschaft Feuerwehrhaus Erbach".to_string(),
            String::new(),
            "14:15".to_string(),
            "14:16".to_string(),
            "1".to_string(),
            String::new(),
        ]];
        let widths = table_column_widths(&headers, &rows, CONTENT_W);
        assert!((widths.iter().sum::<f32>() - CONTENT_W).abs() < 0.01);
        for (i, header) in headers.iter().enumerate() {
            for word in header.to_uppercase().split_whitespace() {
                assert!(text_width(word, 8.0) <= widths[i] - 4.0, "{word} does not fit its column");
            }
        }
        // The columns with the longest content get more room than the narrow time columns.
        assert!(widths[1] > widths[3]);
    }

    #[test]
    fn long_words_are_broken_inside_the_column() {
        let lines = wrap("Donaurieden-Bereitschaftsraum", 8.5, 60.0);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|l| text_width(l, 8.5) <= 60.0 + 8.5));
        assert_eq!(lines.concat(), "Donaurieden-Bereitschaftsraum");
    }

    #[test]
    fn table_with_wrapping_rows_renders() {
        let bytes = render_letter_pdf(&LetterOptions {
            title: "Einsatzbericht".into(),
            brigade: "Feuerwehr Test".into(),
            language: "de".into(),
            date_label: "06.12.2026".into(),
            blocks: vec![Block::Table {
                headers: vec!["Name".into(), "Fahrzeug / Bereitschaft".into(), "Von".into()],
                rows: (0..120)
                    .map(|i| vec![format!("Person {i}, Vorname"), "Bereitschaft Feuerwehrhaus Erbach".into(), "14:15".into()])
                    .collect(),
            }],
            attachments: vec![],
        });
        assert!(bytes.starts_with(b"%PDF-1.4"));
    }

    fn table_pdf(rows: usize) -> String {
        let bytes = render_letter_pdf(&LetterOptions {
            title: "Einsatzbericht".into(),
            brigade: "Feuerwehr Test".into(),
            language: "de".into(),
            date_label: "06.12.2026".into(),
            blocks: vec![
                Block::Paragraph("Vorspann".into()),
                Block::Table {
                    headers: vec!["Name".into(), "Fahrzeug".into(), "Von".into()],
                    rows: (0..rows).map(|i| vec![format!("Person {i}"), "LF 20".into(), "14:15".into()]).collect(),
                },
            ],
            attachments: vec![],
        });
        // The content streams are not compressed: the drawn texts can be counted.
        bytes.iter().map(|b| *b as char).collect()
    }

    #[test]
    fn table_header_repeats_on_every_page() {
        let pdf = table_pdf(120);
        let pages = pdf.matches("(Seite ").count();
        assert!(pages >= 3, "{pages} pages");
        assert_eq!(pdf.matches("(NAME) Tj").count(), pages);
        // A short table keeps one header.
        assert_eq!(table_pdf(5).matches("(NAME) Tj").count(), 1);
    }

    #[test]
    fn heading_stays_with_the_table_that_follows() {
        // Fill the page up to the point where only a heading would fit, then a heading with a table follows.
        for filler in 20..60 {
            let bytes = render_letter_pdf(&LetterOptions {
                title: "Einsatzbericht".into(),
                brigade: "Feuerwehr Test".into(),
                language: "de".into(),
                date_label: "06.12.2026".into(),
                blocks: vec![
                    Block::Lines((0..filler).map(|i| format!("Zeile {i}")).collect()),
                    Block::Heading("Personal".into()),
                    Block::Table { headers: vec!["Name".into(), "Von".into()], rows: (0..5).map(|i| vec![format!("Person {i}"), "14:15".into()]).collect() },
                ],
                attachments: vec![],
            });
            let pdf: String = bytes.iter().map(|b| *b as char).collect();
            for stream in pdf.split("\nstream\n").skip(1) {
                // The page with the heading has the header of the table and its first rows too.
                if stream.contains("(Personal) Tj") {
                    assert!(stream.contains("(NAME) Tj") && stream.contains("(Person 1) Tj"), "{filler} lines: heading without the start of its table");
                }
            }
        }
    }

    #[test]
    fn table_does_not_leave_a_single_row_on_a_page() {
        // Every number of rows near a page break: no page carries one row only (the last page has at least two).
        for rows in 40..60 {
            let pdf = table_pdf(rows);
            // The content streams of the pages: the table rows of the last one.
            let streams: Vec<&str> = pdf.split("\nstream\n").skip(1).collect();
            let on_last = streams.last().map_or(0, |s| s.matches("(LF 20) Tj").count());
            let pages = pdf.matches("(Seite ").count();
            if pages > 1 {
                assert!(on_last >= 2, "{rows} rows: {on_last} row(s) on the last page");
            }
        }
    }

    #[test]
    fn letter_starts_with_pdf_header() {
        let bytes = render_letter_pdf(&LetterOptions {
            title: "Datenschutzhinweis".into(),
            brigade: "Feuerwehr Test".into(),
            language: "de".into(),
            date_label: "30.11.2026".into(),
            blocks: vec![
                Block::Title("Datenschutzhinweis".into()),
                Block::Paragraph("Sehr geehrte(r) Müller, äöüß.".into()),
                Block::Bullets(vec!["Eins".into(), "Zwei".into()]),
            ],
            attachments: vec![PdfAttachment {
                file_name: "auskunft.json".into(),
                description: "JSON".into(),
                mime: "application/json".into(),
                bytes: b"{}".to_vec(),
            }],
        });
        assert!(bytes.starts_with(b"%PDF"));
        assert!(bytes.windows(5).any(|w| w == b"%%EOF"));
        assert!(bytes.windows(13).any(|w| w == b"/EmbeddedFile"));
    }
}
