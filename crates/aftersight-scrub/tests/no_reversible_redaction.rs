//! ADR 0028: blur, pixelation, mosaics and partial opacity are reversible, so
//! none of them may exist in this crate's source.

use std::path::Path;

#[test]
fn no_reversible_image_redaction_in_the_crate() {
    const BANNED: [&str; 9] = [
        "blur",
        "gauss",
        "pixelat",
        "mosaic",
        "opacity",
        "alpha_blend",
        "box_filter",
        "convolv",
        "downsampl",
    ];
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut checked = 0;
    for entry in std::fs::read_dir(&src).expect("src") {
        let path = entry.expect("entry").path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            let text = std::fs::read_to_string(&path).expect("read").to_lowercase();
            for word in BANNED {
                assert!(!text.contains(word), "{} mentions {word}", path.display());
            }
            checked += 1;
        }
    }
    assert!(checked > 10, "the source files were found");
}
