//! Opt-in release check. Use the unpacked portable data folder and an image
//! containing "2026" and "123456"; no installed user data or clipboard needed.
use orbment_core::{OcrEngine, ocr::OcrRouter};
use orbment_vision::ocr_onnx::OnnxOcr;
use std::{path::PathBuf, sync::Arc, time::Duration};

#[test]
#[ignore = "requires a packaged OCR runtime and a synthetic text fixture"]
fn packaged_offline_ocr() {
    let root = PathBuf::from(std::env::var_os("ORBMENT_TEST_DATA").unwrap());
    let png = PathBuf::from(std::env::var_os("ORBMENT_TEST_IMAGE").unwrap());
    let engine = Arc::new(OnnxOcr::new(&root, Duration::from_secs(15)));
    assert!(engine.is_ready());
    let router = OcrRouter::default();
    router.register_offline(engine.clone());
    let selected = router
        .resolve(OcrRouter::detailed_tier("SmartOcr"))
        .unwrap();
    let offline: Arc<dyn OcrEngine> = engine;
    assert!(Arc::ptr_eq(&selected, &offline));
    let mut img = image::open(&png).unwrap().to_rgba8();
    for pixel in img.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    let result = selected
        .recognize_bgra(img.width(), img.height(), img.as_raw())
        .unwrap()
        .unwrap();
    assert!(result.text.contains("2026") && result.text.contains("123456"));
    let from_file = selected.recognize(&png).unwrap();
    assert_eq!(result.text, from_file.text);
    eprintln!(
        "OCR from BGRA and file: {} lines, {} characters",
        result.lines.len(),
        result.text.chars().count()
    );
}
