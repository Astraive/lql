use lql::{
    parse_spanned, parse_spanned_with_max_depth, parse_with_node_spans,
    parse_with_node_spans_and_max_depth, ParsedPipeline, Pipeline,
};

#[test]
fn parsed_pipeline_keeps_its_exhaustive_legacy_struct_literal() {
    let parsed = ParsedPipeline {
        pipeline: Pipeline { statements: vec![] },
        token_spans: vec![],
        statement_spans: vec![],
    };
    assert!(parsed.pipeline.statements.is_empty());

    let spanned: ParsedPipeline = parse_spanned("from events").unwrap();
    let spanned_with_depth: ParsedPipeline =
        parse_spanned_with_max_depth("from events", 8).unwrap();
    assert_eq!(spanned.pipeline.statements.len(), 1);
    assert_eq!(spanned_with_depth.pipeline.statements.len(), 1);
    let structural = parse_with_node_spans("from events").unwrap();
    let structural_with_depth = parse_with_node_spans_and_max_depth("from events", 8).unwrap();
    assert_eq!(structural.node_spans.statements.len(), 1);
    assert_eq!(structural_with_depth.node_spans.statements.len(), 1);
}
