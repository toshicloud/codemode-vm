use std::borrow::Cow;

use super::*;
use crate::{ByteBudget, FuelBudget, RegexEngine};

#[test]
fn shared_file_slices_follow_utf16_boundaries() -> Result<(), VmError> {
    let source: Arc<str> = "a😀z".into();
    let file = FileView::new("x", source.clone(), Some("digest".into()), Label::SECRET);
    let obj: &dyn HostObject = &file;
    assert!(obj.downcast_ref::<BlobHandle>().is_none());
    assert!(
        obj.downcast_ref::<FileView>()
            .is_some_and(|f| Arc::ptr_eq(&source, &f.shared_text()))
    );
    assert_eq!(file.digest(), Some("digest"));
    let mut bytes = ByteBudget::new(0);
    let mut fuel = FuelBudget::default();
    assert!(matches!(
        file.slice_budgeted(1, Some(-1), &mut bytes, &mut fuel)?,
        Cow::Borrowed("😀")
    ));
    assert!(file.slice_budgeted(2, None, &mut bytes, &mut fuel).is_err());
    let mut bytes = ByteBudget::default();
    assert_eq!(file.slice_budgeted(-2, None, &mut bytes, &mut fuel)?, "�z");
    assert_eq!(
        file.slice_budgeted(i64::MIN, Some(2), &mut bytes, &mut fuel)?,
        "a�"
    );
    assert_eq!(
        file.slice_budgeted(i64::MAX, None, &mut bytes, &mut fuel)?,
        ""
    );
    Ok(())
}

#[test]
fn bounded_file_operations_respect_limits_and_roll_back_charges() -> Result<(), VmError> {
    let file = FileView::new("x", "aa\r\nb\naa", None, Label::TRUSTED_LOCAL);
    let mut bytes = ByteBudget::default();
    let mut fuel = FuelBudget::default();
    let regex = RegexEngine::default().compile_budgeted("^aa$", "", &mut bytes, &mut fuel)?;
    assert_eq!(
        file.grep_budgeted(&regex, 1, &mut bytes, &mut fuel)?,
        [(1, "aa")]
    );
    assert!(
        file.grep_budgeted(&regex, 0, &mut bytes, &mut fuel)?
            .is_empty()
    );
    assert_eq!(
        file.lines_budgeted(2, usize::MAX, &mut bytes, &mut fuel)?,
        ["b", "aa"]
    );
    assert_eq!(
        file.numbered_budgeted(2, 2, &mut bytes, &mut fuel)?,
        "2: b\n3: aa\n"
    );
    let mut small = ByteBudget::new(6);
    assert!(file.numbered_budgeted(1, 2, &mut small, &mut fuel).is_err());
    assert_eq!(small.used(), 0);
    assert!(
        file.grep_budgeted(&regex, 2, &mut bytes, &mut FuelBudget::new(8))
            .is_err()
    );
    Ok(())
}

#[test]
fn search_prefix_shares_hits_without_exposing_the_tail() -> Result<(), VmError> {
    let hits = SearchHits::new(
        vec![
            SearchHit::new("z", 1, "a"),
            SearchHit::new("b", 9, "b"),
            SearchHit::new("z", 10, "c"),
            SearchHit::new("hidden", 2, "d"),
        ],
        Label::UNTRUSTED_EXTERNAL,
    );
    let prefix = hits.take(3).take(usize::MAX);
    assert!(std::ptr::eq(
        &hits.iter().as_slice()[0],
        &prefix.iter().as_slice()[0]
    ));
    assert_eq!(prefix.label(), Label::UNTRUSTED_EXTERNAL);
    assert!(prefix.get(3).is_none());
    assert_eq!(prefix.to_json().as_array().map(Vec::len), Some(3));
    let mut fuel = FuelBudget::default();
    assert!(
        prefix
            .files_budgeted(&mut ByteBudget::new(0), &mut fuel)
            .is_err()
    );
    assert_eq!(
        prefix.files_budgeted(&mut ByteBudget::default(), &mut fuel)?,
        ["z", "b"]
    );
    Ok(())
}

#[test]
fn diagnostics_remain_structured_and_blob_payload_stays_opaque() {
    let diagnostic = serde_json::json!({"line": 2, "message": "<error>"});
    let diff = DiffResult::new("x", true, vec![], vec![diagnostic.clone()], Label::SECRET);
    assert_eq!(diff.to_json()["diagnostics"][0], diagnostic);
    assert_eq!(diff.label(), Label::SECRET);
    let blob = BlobHandle::new("u", "image/png", [1u8, 2], Label::SECRET);
    assert_eq!(blob.byte_len(), 2);
    assert_eq!(
        blob.to_json(),
        serde_json::json!({"uri":"u","media_type":"image/png","bytes":2})
    );
}
