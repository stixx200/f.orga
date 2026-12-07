//! Styled Excel workbooks (Nest `addStyledSheet` / list `renderXlsx` meta rows).

use rust_xlsxwriter::{Color, Format, FormatAlign, FormatBorder, Workbook, XlsxError};

/// One sheet in the brigade style: title, subtitle, optional purpose/footer, white-on-red header, alternating rows.
pub struct StyledSheet {
    pub name: String,
    pub title: String,
    pub subtitle: String,
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub widths: Vec<f64>,
    /// Cells (row, column, value) written as numbers instead of text (Nest keeps numbers numeric).
    pub numeric: Vec<(usize, usize, f64)>,
    /// Nest list `PURPOSE_LABEL: purpose` row above the table (L11).
    pub purpose: Option<String>,
    /// Nest list personal-data notice below the table (L11).
    pub footer: Option<String>,
}

impl StyledSheet {
    /// Cells that hold a plain number ("7", "70.5", "-3") become numeric cells (Nest writes numbers as numbers).
    pub fn mark_numbers(&mut self) {
        let plain = |t: &str| {
            let t = t.strip_prefix('-').unwrap_or(t);
            let (int, frac) = t.split_once('.').map_or((t, None), |(a, b)| (a, Some(b)));
            !int.is_empty()
                && int.chars().all(|c| c.is_ascii_digit())
                && (int == "0" || !int.starts_with('0'))
                && frac.is_none_or(|f| !f.is_empty() && f.chars().all(|c| c.is_ascii_digit()))
        };
        for (r, row) in self.rows.iter().enumerate() {
            for (c, value) in row.iter().enumerate() {
                if plain(value) {
                    if let Ok(n) = value.parse::<f64>() {
                        self.numeric.push((r, c, n));
                    }
                }
            }
        }
    }

    /// Sheet without purpose/footer meta rows (module exports, handover, …).
    pub fn plain(
        name: impl Into<String>,
        title: impl Into<String>,
        subtitle: impl Into<String>,
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
        widths: Vec<f64>,
    ) -> Self {
        Self {
            name: name.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            headers,
            rows,
            widths,
            numeric: Vec::new(),
            purpose: None,
            footer: None,
        }
    }
}

/// Builds an `.xlsx` workbook with one or more styled sheets.
pub fn render_styled_workbook(sheets: &[StyledSheet]) -> Result<Vec<u8>, XlsxError> {
    let mut workbook = Workbook::new();

    let title_fmt = Format::new()
        .set_bold()
        .set_font_name("Arial")
        .set_font_size(14)
        .set_font_color(Color::RGB(0x8C_1D_18));
    let subtitle_fmt = Format::new()
        .set_font_name("Arial")
        .set_font_size(10)
        .set_font_color(Color::RGB(0x59_59_59));
    let footer_fmt = Format::new()
        .set_italic()
        .set_font_name("Arial")
        .set_font_size(9)
        .set_font_color(Color::RGB(0x59_59_59));
    let header_fmt = Format::new()
        .set_bold()
        .set_font_name("Arial")
        .set_font_size(10)
        .set_font_color(Color::RGB(0xFF_FF_FF))
        .set_background_color(Color::RGB(0x8C_1D_18));
    let cell_fmt = Format::new()
        .set_font_name("Arial")
        .set_font_size(10)
        .set_font_color(Color::RGB(0x22_22_22))
        .set_align(FormatAlign::Top)
        .set_text_wrap()
        .set_border_bottom(FormatBorder::Thin)
        .set_border_color(Color::RGB(0xE0_D2_D0));
    let alt_fmt = Format::new()
        .set_font_name("Arial")
        .set_font_size(10)
        .set_font_color(Color::RGB(0x22_22_22))
        .set_align(FormatAlign::Top)
        .set_text_wrap()
        .set_border_bottom(FormatBorder::Thin)
        .set_border_color(Color::RGB(0xE0_D2_D0))
        .set_background_color(Color::RGB(0xFB_F7_F6));

    for sheet in sheets {
        let worksheet = workbook.add_worksheet();
        let name: String = sheet.name.chars().take(31).collect();
        worksheet.set_name(&name)?;

        let mut row: u32 = 0;
        worksheet.write_string_with_format(row, 0, &sheet.title, &title_fmt)?;
        row += 1;
        worksheet.write_string_with_format(row, 0, &sheet.subtitle, &subtitle_fmt)?;
        row += 1;
        if let Some(purpose) = &sheet.purpose {
            worksheet.write_string_with_format(row, 0, purpose, &subtitle_fmt)?;
            row += 1;
        }
        let header_row = row;
        worksheet.set_freeze_panes(header_row + 1, 0)?;
        for (col, header) in sheet.headers.iter().enumerate() {
            worksheet.write_string_with_format(header_row, col as u16, &header.to_uppercase(), &header_fmt)?;
        }
        row = header_row + 1;
        for (row_i, values) in sheet.rows.iter().enumerate() {
            let fmt = if row_i % 2 == 1 { &alt_fmt } else { &cell_fmt };
            for (col, value) in values.iter().enumerate() {
                if let Some((_, _, number)) = sheet.numeric.iter().find(|(r, c, _)| *r == row_i && *c == col) {
                    worksheet.write_number_with_format(row, col as u16, *number, fmt)?;
                } else {
                    worksheet.write_string_with_format(row, col as u16, value, fmt)?;
                }
            }
            row += 1;
        }
        if let Some(footer) = &sheet.footer {
            // Printed page footer as in Nest `headerFooter.oddFooter`.
            let page = if footer.starts_with("Personal data") { "Page" } else { "Seite" };
            worksheet.set_footer(format!("&L{footer}&R{page} &P/&N"));
            row += 1; // blank row like Nest
            worksheet.write_string_with_format(row, 0, footer, &footer_fmt)?;
        }
        for (i, width) in sheet.widths.iter().enumerate() {
            worksheet.set_column_width(i as u16, *width)?;
        }
    }

    workbook.save_to_buffer()
}
