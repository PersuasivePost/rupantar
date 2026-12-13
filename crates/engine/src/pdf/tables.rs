//! Export for digital PDFs with full axis-aligned ruled grids.

use std::path::{Path, PathBuf};

use pdfium_render::prelude::{
    PdfPage, PdfPageIndex, PdfPageObjectCommon, PdfPageObjectsCommon, PdfPageRenderRotation, PdfPages, PdfPathSegmentType,
    PdfPathSegments, PdfRect, Pdfium, PdfiumError,
};
use rust_xlsxwriter::{Format, Workbook};

use crate::{create_unique_sibling, sheets::as_number, write_all_or_nothing, EngineError, Job, Result};

use super::{clean_text, pdfium_error};

// PDF points. Keep this small compared with a cell, so nearby drawing edges aren't merged.
const RULE_TOLERANCE: f32 = 0.5;
const MAX_RULES: usize = 512;
const MAX_OBJECTS: usize = 20_000;
const MAX_CELLS: usize = 250_000;
const MAX_WORKBOOK_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Rule {
    at: f32,
    start: f32,
    end: f32,
}

impl Rule {
    fn covers(self, start: f32, end: f32) -> bool {
        self.start <= start + RULE_TOLERANCE && self.end >= end - RULE_TOLERANCE
    }

    fn intersects(self, crossing: Rule) -> bool {
        self.covers(crossing.at, crossing.at) && crossing.covers(self.at, self.at)
    }
}

#[derive(Default)]
struct Rulings {
    horizontal: Vec<Rule>,
    vertical: Vec<Rule>,
    other: Vec<PdfRect>,
    contains_image: bool,
}

impl Rulings {
    fn line(&mut self, from: (f32, f32), to: (f32, f32)) -> bool {
        let (dx, dy) = ((from.0 - to.0).abs(), (from.1 - to.1).abs());
        if dy <= RULE_TOLERANCE && dx > RULE_TOLERANCE {
            self.horizontal.push(Rule {
                at: from.1,
                start: from.0.min(to.0),
                end: from.0.max(to.0),
            });
        } else if dx <= RULE_TOLERANCE && dy > RULE_TOLERANCE {
            self.vertical.push(Rule {
                at: from.0,
                start: from.1.min(to.1),
                end: from.1.max(to.1),
            });
        } else {
            return dx <= RULE_TOLERANCE && dy <= RULE_TOLERANCE;
        }
        true
    }

    fn read(page: &PdfPage, job: &Job, page_number: usize) -> Result<Self> {
        let mut rules = Self::default();
        let objects = page.objects();
        for index in 0..objects.len() {
            job.check()?;
            let object = objects.get(index).map_err(pdfium_error)?;
            // A form may contain another table and cannot be ignored.
            if object.as_x_object_form_object().is_some() {
                return Err(unsupported(page_number, "nested form objects are not supported"));
            }
            rules.contains_image |= object.as_image_object().is_some();
            let Some(path) = object.as_path_object() else {
                continue;
            };
            if !path.is_stroked().map_err(pdfium_error)? {
                continue;
            }
            let segments = path.segments().transform(path.matrix().map_err(pdfium_error)?);
            let mut previous = None;
            let mut start = None;
            let mut orthogonal = true;
            let count = segments.len();
            if count as usize > MAX_OBJECTS {
                return Err(unsupported(page_number, "too many path segments"));
            }
            for index in 0..count {
                job.check()?;
                let segment = segments.get(index).map_err(pdfium_error)?;
                let (x, y) = segment.point();
                let point = (x.value, y.value);
                if !point.0.is_finite() || !point.1.is_finite() {
                    return Err(unsupported(page_number, "invalid path coordinates"));
                }
                match (segment.segment_type(), previous) {
                    (PdfPathSegmentType::MoveTo, _) => start = Some(point),
                    (PdfPathSegmentType::LineTo, Some(from)) => orthogonal &= rules.line(from, point),
                    (PdfPathSegmentType::Unknown, _) => {
                        return Err(unsupported(page_number, "a path segment could not be read"));
                    }
                    _ => orthogonal = false,
                }
                previous = Some(point);
                if segment.is_close() {
                    orthogonal &= start.is_some_and(|start| rules.line(point, start));
                    previous = start;
                }
                if rules.horizontal.len() + rules.vertical.len() > MAX_RULES {
                    return Err(unsupported(page_number, "too many rulings"));
                }
            }
            if !orthogonal {
                rules.other.push(object.bounds().map_err(pdfium_error)?.to_rect());
            }
        }
        Ok(rules)
    }
}

struct Grid {
    x: Vec<f32>,
    y: Vec<f32>,
}

impl Grid {
    fn detect(rules: &Rulings, page_number: usize) -> Result<Option<Self>> {
        fn axes(lines: &[Rule], transverse: &[Rule]) -> Vec<f32> {
            let mut values: Vec<_> = lines
                .iter()
                .filter(|line| {
                    let mut crossings = transverse.iter().filter(|other| line.intersects(**other));
                    crossings
                        .next()
                        .is_some_and(|first| crossings.any(|other| (other.at - first.at).abs() > RULE_TOLERANCE))
                })
                .map(|rule| rule.at)
                .collect();
            values.sort_by(f32::total_cmp);
            values.dedup_by(|a, b| (*a - *b).abs() <= RULE_TOLERANCE);
            values
        }

        let x = axes(&rules.vertical, &rules.horizontal);
        let y = axes(&rules.horizontal, &rules.vertical);
        if x.len() < 2 || y.len() < 2 {
            return Ok(None);
        }
        let grid = Self { x, y };
        // An interior line can look like an outer ruling when a border is missing.
        if Self::has_unmatched_rule(&rules.vertical, &grid.x, &grid.y)
            || Self::has_unmatched_rule(&rules.horizontal, &grid.y, &grid.x)
        {
            return Err(unsupported(page_number, "rulings do not form one complete rectangular table"));
        }
        // A plain closed frame is not a table.
        if grid.x.len() == 2 && grid.y.len() == 2 {
            return Ok(None);
        }
        let complete = |coordinates: &[f32], span: &[f32], lines: &[Rule]| {
            let start = span[0];
            let end = span[span.len() - 1];
            coordinates.iter().all(|&axis| {
                lines
                    .iter()
                    .any(|rule| (rule.at - axis).abs() <= RULE_TOLERANCE && rule.covers(start, end))
            })
        };
        if grid.x.len() < 3
            || grid.y.len() < 3
            || !complete(&grid.x, &grid.y, &rules.vertical)
            || !complete(&grid.y, &grid.x, &rules.horizontal)
            || rules.other.iter().any(|rect| grid.overlaps(rect))
        {
            return Err(unsupported(page_number, "rulings do not form one complete rectangular table"));
        }
        Ok(Some(grid))
    }

    fn has_unmatched_rule(rules: &[Rule], axes: &[f32], span: &[f32]) -> bool {
        let start = span[0];
        let end = span[span.len() - 1];
        rules.iter().any(|rule| {
            let crosses_grid = rule.at >= axes[0] - RULE_TOLERANCE
                && rule.at <= axes[axes.len() - 1] + RULE_TOLERANCE
                && rule.start < end - RULE_TOLERANCE
                && rule.end > start + RULE_TOLERANCE;
            crosses_grid
                && (rule.start < start - RULE_TOLERANCE
                    || rule.end > end + RULE_TOLERANCE
                    || !axes.iter().any(|&axis| (rule.at - axis).abs() <= RULE_TOLERANCE))
        })
    }

    fn overlaps(&self, rect: &PdfRect) -> bool {
        self.x[0] < rect.right().value
            && rect.left().value < self.x[self.x.len() - 1]
            && self.y[0] < rect.top().value
            && rect.bottom().value < self.y[self.y.len() - 1]
    }

    fn cell(&self, rect: &PdfRect) -> Option<(usize, usize)> {
        fn band(edges: &[f32], start: f32, end: f32) -> Option<usize> {
            edges.windows(2).position(|pair| start >= pair[0] && end <= pair[1])
        }
        let col = band(&self.x, rect.left().value, rect.right().value)?;
        let from_bottom = band(&self.y, rect.bottom().value, rect.top().value)?;
        Some((self.y.len() - 2 - from_bottom, col))
    }
}

fn unsupported(page_number: usize, reason: &str) -> EngineError {
    EngineError::UnsupportedFormat(format!("cannot export the table on PDF page {page_number}: {reason}"))
}

struct TextRun {
    left: f32,
    right: f32,
    baseline: f32,
    value: String,
}

// Keep runs on each baseline in reading order; preserve a new baseline as a wrapped line.
fn cell_text(mut runs: Vec<TextRun>, page_number: usize) -> Result<String> {
    runs.sort_by(|a, b| b.baseline.total_cmp(&a.baseline));
    let mut value = String::new();
    let mut start = 0;
    while start < runs.len() {
        let baseline = runs[start].baseline;
        let end = runs[start..]
            .iter()
            .position(|run| baseline - run.baseline > RULE_TOLERANCE)
            .map_or(runs.len(), |size| start + size);
        if start > 0 {
            value.push('\n');
        }
        let line = &mut runs[start..end];
        line.sort_by(|a, b| a.left.total_cmp(&b.left));
        let mut right = line[0].left;
        for run in line {
            if run.left < right - RULE_TOLERANCE {
                return Err(unsupported(page_number, "text runs overlap within one cell"));
            }
            if run.left - right > 1.5 {
                value.push(' ');
            }
            value.push_str(&run.value);
            right = right.max(run.right);
        }
        start = end;
    }
    Ok(value)
}

fn table(page: &PdfPage, page_number: usize, job: &Job, cells: &mut usize) -> Result<Option<Vec<Vec<String>>>> {
    if page.rotation().map_err(pdfium_error)? != PdfPageRenderRotation::None {
        return Err(unsupported(page_number, "rotated pages are not supported"));
    }
    let objects = page.objects();
    if objects.len() > MAX_OBJECTS {
        return Err(unsupported(page_number, "too many page objects"));
    }
    let rules = Rulings::read(page, job, page_number)?;
    let Some(grid) = Grid::detect(&rules, page_number)? else {
        // An image-only page could hide more records from an earlier page.
        if rules.contains_image && page.text().map_err(pdfium_error)?.is_empty() {
            return Err(unsupported(page_number, "image-only pages require OCR"));
        }
        return Ok(None);
    };
    let (rows, cols) = (grid.y.len() - 1, grid.x.len() - 1);
    *cells += rows * cols;
    if *cells > MAX_CELLS {
        return Err(unsupported(page_number, "too many workbook cells"));
    }

    let page_text = page.text().map_err(pdfium_error)?;
    let mut data: Vec<Vec<Vec<TextRun>>> = (0..rows).map(|_| (0..cols).map(|_| Vec::new()).collect()).collect();
    for index in 0..objects.len() {
        job.check()?;
        let object = objects.get(index).map_err(pdfium_error)?;
        if object.as_path_object().is_some() {
            continue;
        }
        let rect = object.bounds().map_err(pdfium_error)?.to_rect();
        if !grid.overlaps(&rect) {
            continue;
        }
        let text = object
            .as_text_object()
            .ok_or_else(|| unsupported(page_number, "non-text content overlaps the table"))?;
        let raw = clean_text(&page_text.for_object(text));
        let value = raw.trim();
        if value.is_empty() || value.contains('\u{fffd}') || value.contains('\n') {
            return Err(unsupported(page_number, "cannot read a text run reliably"));
        }
        let matrix = text.matrix().map_err(pdfium_error)?;
        if matrix.b().abs() > 0.001 || matrix.c().abs() > 0.001 || matrix.a() <= 0.0 || matrix.d() <= 0.0 {
            return Err(unsupported(page_number, "rotated or skewed table text is not supported"));
        }
        let chars = text.chars(&page_text).map_err(pdfium_error)?;
        let mut glyph_bottom = rect.bottom();
        for index in 0..chars.len() {
            job.check()?;
            let glyph = chars.get(index).map_err(pdfium_error)?;
            glyph_bottom = glyph_bottom.min(glyph.tight_bounds().map_err(pdfium_error)?.bottom());
        }
        let glyph_bounds = PdfRect::new(glyph_bottom, rect.left(), rect.top(), rect.right());
        let (row, col) = grid
            .cell(&glyph_bounds)
            .ok_or_else(|| unsupported(page_number, "a text run crosses a row or column boundary"))?;
        data[row][col].push(TextRun {
            left: rect.left().value,
            right: rect.right().value,
            baseline: matrix.f(),
            value: value.to_string(),
        });
    }
    let rows: Vec<Vec<String>> = data
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|runs| cell_text(runs, page_number))
                .collect::<Result<_>>()
        })
        .collect::<Result<_>>()?;
    if rows.iter().all(|row| row.iter().all(String::is_empty)) {
        return Err(unsupported(page_number, "the ruled grid has no readable text"));
    }
    Ok(Some(rows))
}

type PageReader = for<'a> fn(&PdfPages<'a>, PdfPageIndex) -> std::result::Result<PdfPage<'a>, PdfiumError>;

fn workbook(pdfium: &Pdfium, input: &Path, job: &Job, read_page: PageReader) -> Result<Vec<u8>> {
    let document = pdfium.load_pdf_from_file(input, None).map_err(pdfium_error)?;
    let mut workbook = Workbook::new();
    let wrap = Format::new().set_text_wrap();
    let mut cells = 0;
    let mut worksheets = 0;
    let pages = document.pages();
    for index in 0..pages.len() {
        job.check()?;
        let page_number = index as usize + 1;
        let page = read_page(pages, index)
            .map_err(|error| EngineError::Pdfium(format!("could not read PDF page {page_number}: {error:?}")))?;
        let Some(rows) = table(&page, page_number, job, &mut cells)? else {
            continue;
        };
        worksheets += 1;
        let sheet = workbook.add_worksheet();
        sheet.set_name(format!("Page {page_number}"))?;
        let number_columns: Vec<_> = rows[0]
            .iter()
            .map(|heading| {
                matches!(
                    heading.to_ascii_lowercase().as_str(),
                    "amount" | "price" | "total" | "cost" | "quantity" | "qty" | "rate"
                )
            })
            .collect();
        for (index, row) in rows.iter().enumerate() {
            job.check()?;
            for (col, value) in row.iter().enumerate().filter(|(_, value)| !value.is_empty()) {
                // Ruling counts bound the indices to far below XLSX worksheet limits.
                let row = index as u32;
                let column = col as u16;
                if let Some(value) = (index > 0 && number_columns[col]).then(|| as_number(value)).flatten() {
                    sheet.write_number(row, column, value)?;
                } else if value.contains('\n') {
                    sheet.write_string_with_format(row, column, value, &wrap)?;
                } else {
                    sheet.write_string(row, column, value)?;
                }
            }
        }
        sheet.autofit();
    }
    job.check()?;
    if worksheets == 0 {
        return Err(EngineError::Empty("No supported digital tables found in this PDF".into()));
    }
    Ok(workbook.save_to_buffer()?)
}

pub(super) fn convert(pdfium: &Pdfium, inputs: &[PathBuf], job: &Job) -> Result<Vec<PathBuf>> {
    convert_with_page_reader(pdfium, inputs, job, |pages, index| pages.get(index))
}

fn convert_with_page_reader(pdfium: &Pdfium, inputs: &[PathBuf], job: &Job, read_page: PageReader) -> Result<Vec<PathBuf>> {
    // Validate the entire selection before creating any output, including a valid file
    // followed by an ambiguous or empty one.
    let mut books = Vec::with_capacity(inputs.len());
    let mut total_bytes = 0;
    for (index, input) in inputs.iter().enumerate() {
        job.report(index as f32 / inputs.len() as f32, "Reading PDF tables");
        job.check()?;
        let bytes = workbook(pdfium, input, job, read_page)?;
        total_bytes += bytes.len();
        if total_bytes > MAX_WORKBOOK_BYTES {
            return Err(EngineError::InvalidOption("too much XLSX output in one selection".into()));
        }
        books.push(bytes);
    }

    job.check()?;
    let mut files = Vec::with_capacity(inputs.len());
    for (input, bytes) in inputs.iter().zip(books) {
        match create_unique_sibling(input, "converted", Some("xlsx")) {
            Ok((file, path)) => files.push((file, path, bytes)),
            Err(error) => {
                for (file, path, _) in files {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                }
                return Err(error);
            }
        }
    }
    write_all_or_nothing(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_to_xlsx_aborts_after_a_later_page_read_failure() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let library_dir = project.join("../../src-tauri/resources/pdfium");
        let Some(library) = super::super::find_pdfium(&[library_dir]) else {
            assert!(
                std::env::var_os("RUPANTAR_PDF_TABLE_TEST_REQUIRED").is_none(),
                "pinned PDFium is required for the later-read regression"
            );
            eprintln!("skipping PDF page read failure: PDFium not found");
            return;
        };
        let pdfium = super::super::pdfium(&library).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("parts-two-pages.pdf");
        std::fs::copy(project.join("tests/fixtures/ruled-tables/parts-two-pages.pdf"), &input).unwrap();

        fn read_with_failure<'a>(pages: &PdfPages<'a>, index: PdfPageIndex) -> std::result::Result<PdfPage<'a>, PdfiumError> {
            // Page one loads and builds a worksheet. Force a real indexed-read error
            // when the converter asks for the second page.
            pages.get(if index == 1 { pages.len() } else { index })
        }

        let error =
            convert_with_page_reader(pdfium, std::slice::from_ref(&input), &Job::default(), read_with_failure).unwrap_err();
        assert!(matches!(error, EngineError::Pdfium(message) if message.contains("could not read PDF page 2")));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        assert!(input.is_file());
    }
}
