use lql::{parse_spanned, ParsedPipeline, Pipeline};

#[test]
fn parsed_pipeline_keeps_its_exhaustive_legacy_struct_literal() {
    let parsed = ParsedPipeline {
        pipeline: Pipeline { statements: vec![] },
        token_spans: vec![],
        statement_spans: vec![],
    };
    assert!(parsed.pipeline.statements.is_empty());

    let spanned = parse_spanned("from events").unwrap();
    assert_eq!(spanned.pipeline.statements.len(), 1);
    assert_eq!(spanned.node_spans.statements.len(), 1);
}
