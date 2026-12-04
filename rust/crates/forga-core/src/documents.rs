//! Download helpers for letters (PDF) and styled Excel workbooks (Nest `renderLetterPdf` / `addStyledSheet`).
//! Layout is pragmatic: content fields and HTTP behaviour match Nest; pixel-perfect pdfmake layout is not a goal.

mod pdf;
mod xlsx;

pub use pdf::{
    render_certificates_pdf, render_letter_pdf, Block, Certificate, CertificatesOptions, LetterOptions,
    PdfAttachment,
};
pub use xlsx::{render_styled_workbook, StyledSheet};

use axum::body::Body;
use axum::http::{header, HeaderValue};
use axum::response::Response;

pub const PDF_CONTENT_TYPE: &str = "application/pdf";
pub const XLSX_CONTENT_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

/// Binary download/inline response with Nest-like `Content-Disposition` and `Cache-Control: no-store`.
pub fn file_response(bytes: Vec<u8>, content_type: &'static str, filename: &str, inline: bool) -> Response {
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    let disposition = if inline { "inline" } else { "attachment" };
    if let Ok(value) = HeaderValue::from_str(&format!("{disposition}; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
