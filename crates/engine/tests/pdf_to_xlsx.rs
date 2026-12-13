use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use calamine::{open_workbook_auto, Data, Reader};
use engine::{catalog, mime, EngineConfig, EngineError, Job, Options, Registry};

const SOURCE: &str = "fixtures/ruled-tables";

fn input(dir: &Path, filename: &str) -> PathBuf {
    let path = dir.join(filename);
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(SOURCE)
        .join(filename);
    std::fs::copy(fixture, &path).unwrap();
    path
}

fn registry() -> Option<Registry> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src-tauri/resources/pdfium");
    let library = engine::pdf::find_pdfium(&[dir]);
    if library.is_none() {
        assert!(
            std::env::var_os("RUPANTAR_PDF_TABLE_TEST_REQUIRED").is_none(),
            "pinned PDFium is required for native PDF to XLSX tests"
        );
        eprintln!("skipping PDF to XLSX: PDFium not found");
        return None;
    }
    Some(Registry::with_config(&EngineConfig {
        pdfium_path: library,
        ..EngineConfig::default()
    }))
}

fn run(registry: &Registry, inputs: &[PathBuf], job: &Job) -> engine::Result<engine::Run> {
    let mimes = vec![mime::PDF.to_string(); inputs.len()];
    registry.run_job(&mimes, &catalog::op("pdf.to_xlsx"), inputs, &Options::new(), job)
}

fn string(value: &str) -> Data {
    Data::String(value.into())
}

#[test]
fn pdf_to_xlsx_needs_pdfium() {
    let registry = Registry::with_config(&EngineConfig::default());
    let dir = tempfile::tempdir().unwrap();
    let source = input(dir.path(), "parts-two-pages.pdf");
    let operation = registry
        .operations(mime::PDF)
        .into_iter()
        .find(|op| op.id == "pdf.to_xlsx")
        .unwrap();
    assert!(!operation.available);
    let error = run(&registry, &[source], &Job::default()).unwrap_err();
    assert!(matches!(error, EngineError::ToolMissing(tool) if tool == "pdfium"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn pdf_to_xlsx_preserves_cells_on_shifted_pages_without_overwriting() {
    let Some(registry) = registry() else { return };
    let dir = tempfile::tempdir().unwrap();
    let source = input(dir.path(), "parts-two-pages.pdf");
    let previous = dir.path().join("parts-two-pages (converted).xlsx");
    std::fs::write(&previous, b"existing fictional output").unwrap();
    let operation = registry
        .operations(mime::PDF)
        .into_iter()
        .find(|op| op.id == "pdf.to_xlsx")
        .unwrap();
    assert!(operation.available);
    let result = run(&registry, &[source], &Job::default()).unwrap();
    assert_eq!(result.outputs, [dir.path().join("parts-two-pages (converted 2).xlsx")]);
    assert_eq!(std::fs::read(previous).unwrap(), b"existing fictional output");

    let mut book = open_workbook_auto(&result.outputs[0]).unwrap();
    assert_eq!(book.sheet_names(), ["Page 1", "Page 2"]);
    let first = book.worksheet_range("Page 1").unwrap();
    let second = book.worksheet_range("Page 2").unwrap();
    let headers = ["SKU", "Description", "Amount", "Note"].map(string);
    let expected_first = [
        headers.clone(),
        [string("00017"), string("Harbor brackets"), Data::Float(102.35), Data::Empty],
        [
            string("00042"),
            string("Spare clamps set\nwith two clips"),
            Data::Empty,
            string("Hold for source"),
        ],
    ];
    let expected_second = [
        headers,
        [string("00009"), string("Workshop washers"), Data::Float(7.65), Data::Empty],
        [
            string("00073"),
            string("Control marker"),
            Data::Float(0.0),
            string("No charge"),
        ],
    ];
    assert_eq!(first.rows().collect::<Vec<_>>(), expected_first);
    assert_eq!(second.rows().collect::<Vec<_>>(), expected_second);
}

#[test]
fn pdf_to_xlsx_writes_formula_like_content_as_literal_text() {
    let Some(registry) = registry() else { return };
    let dir = tempfile::tempdir().unwrap();
    let source = input(dir.path(), "parts-formula-text.pdf");
    let output = run(&registry, &[source], &Job::default()).unwrap().outputs.remove(0);
    let mut book = open_workbook_auto(output).unwrap();
    let range = book.worksheet_range("Page 1").unwrap();
    let expected = [
        ["SKU", "Description", "Amount", "Note"].map(string),
        [string("713"), string("=1+1"), Data::Float(24.10), string("@SUM(1,2)")],
        [string("00008"), string("+2+3"), Data::Float(-3.25), string("-8+1")],
    ];
    assert_eq!(range.rows().collect::<Vec<_>>(), expected);
    assert!(book.worksheet_formula("Page 1").unwrap().is_empty());
}

#[test]
fn pdf_to_xlsx_skips_prose_and_names_the_source_page() {
    let Some(registry) = registry() else { return };
    let dir = tempfile::tempdir().unwrap();
    for (fixture, page) in [("parts-and-prose.pdf", "Page 1"), ("prose-and-parts.pdf", "Page 2")] {
        let source = input(dir.path(), fixture);
        let output = run(&registry, &[source], &Job::default()).unwrap().outputs.remove(0);
        let mut book = open_workbook_auto(output).unwrap();
        assert_eq!(book.sheet_names(), [page]);
        let range = book.worksheet_range(page).unwrap();
        assert_eq!(range.height(), 3);
        assert_eq!(range.get((2, 0)), Some(&string("00042")));
    }
}

#[test]
fn pdf_to_xlsx_rejects_empty_and_ambiguous_input_without_partial_workbooks() {
    let Some(registry) = registry() else { return };
    let dir = tempfile::tempdir().unwrap();
    let prose = input(dir.path(), "workshop-prose.pdf");
    let valid = input(dir.path(), "parts-two-pages.pdf");
    let ambiguous = input(dir.path(), "parts-ambiguous.pdf");
    let mixed = input(dir.path(), "parts-and-ambiguous.pdf");
    let merged = input(dir.path(), "parts-merged.pdf");
    let job = Job::default();
    let error = run(&registry, &[prose], &job).unwrap_err();
    assert!(matches!(error, EngineError::Empty(message) if message.contains("No supported digital tables")));
    let error = run(&registry, &[valid, ambiguous], &job).unwrap_err();
    assert!(matches!(error, EngineError::UnsupportedFormat(message) if message.contains("crosses a row or column")));
    let error = run(&registry, &[mixed], &job).unwrap_err();
    assert!(matches!(error, EngineError::UnsupportedFormat(message) if message.contains("page 2")));
    let error = run(&registry, &[merged], &job).unwrap_err();
    assert!(matches!(error, EngineError::UnsupportedFormat(message) if message.contains("complete rectangular table")));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 5);
}

#[test]
fn pdf_to_xlsx_rejects_incomplete_right_and_bottom_rulings_after_a_valid_page() {
    let Some(registry) = registry() else { return };
    let dir = tempfile::tempdir().unwrap();
    for name in ["parts-missing-right.pdf", "parts-missing-bottom.pdf"] {
        let source = input(dir.path(), name);
        let error = run(&registry, &[source], &Job::default()).unwrap_err();
        assert!(
            matches!(error, EngineError::UnsupportedFormat(message)
                if message.contains("page 2") && message.contains("complete rectangular table")),
            "{name} should stop the entire export"
        );
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn pdf_to_xlsx_cancel_leaves_only_the_inputs() {
    let Some(registry) = registry() else { return };
    let dir = tempfile::tempdir().unwrap();
    let one = input(dir.path(), "parts-two-pages.pdf");
    let two = input(dir.path(), "parts-formula-text.pdf");
    // Cancel when the first workbook was built and the second is about to start. It should
    // still be safe to abort because no sibling paths have been created.
    let job = Arc::new_cyclic(|weak: &Weak<Job>| {
        let job = weak.clone();
        Job::new(move |progress| {
            if progress.fraction > 0.0 {
                job.upgrade().unwrap().cancel();
            }
        })
    });
    assert!(matches!(run(&registry, &[one, two], &job), Err(EngineError::Cancelled)));
    assert!(job.is_cancelled());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}
