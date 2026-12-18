# LQL Grammar Specification

- **Crate version:** `0.5.1`
- **Language version:** `0.1`
- **Source of truth:** `src/lexer.rs`, `src/parser.rs`, `src/ast.rs`

## 1. Lexical Structure

### Whitespace and Comments

- ASCII whitespace separates tokens.
- Line comments begin with `#` and run to the end of the line (`\n` or EOF).

### Identifiers and Dotted Paths

- Identifiers start with an ASCII letter or `_`, followed by zero or more ASCII letters, digits, or `_`.
- Keywords are matched case-insensitively (e.g., `from`, `FROM`, `Where`).
- Dotted field references (such as `http.status_code` or `attrs.region`) are parsed as `ident ('.' ident)*`.

### Named Parameters

- External parameters use the syntax `$name`, where `name` is one or more ASCII alphanumeric or `_` characters.
- A bare `$` without a valid identifier name is a lexical error (`LQL001`).

### Literals

| Kind | Syntax | Notes |
| --- | --- | --- |
| String | `"..."` or `'...'` | Supports escape sequences `\n`, `\t`, `\\`, and the enclosing quote (`\"` or `\'`) |
| Integer | `[0-9]+` | Signed 64-bit integer (`i64`) |
| Float | `[0-9]+'.'[0-9]*` | 64-bit IEEE float (`f64`) |
| Boolean | `true`, `false` | Case-insensitive |
| Null | `null`, `none` | Case-insensitive |
| Duration | `<uint><unit>` | Units: `ms`; `s`/`sec`/`secs`/`second`/`seconds`; `m`/`min`/`mins`/`minute`/`minutes`; `h`/`hr`/`hrs`/`hour`/`hours`; `d`/`day`/`days`; `w`/`week`/`weeks` |

## 2. Pipeline Grammar

Every LQL query is a left-to-right pipeline beginning with zero or more optional `let` bindings followed by a `from` stage and zero or more stages separated by `|`:

```ebnf
pipeline       = let_stage* from_stage ( "|" stage )* ;

let_stage      = "let" ident "=" expr [ ";" ] ;

from_stage     = "from" ident ;

stage          = where_stage
               | summarize_stage
               | sort_stage
               | limit_stage
               | offset_stage
               | distinct_stage
               | project_stage
               | project_away_stage
               | project_rename_stage
               | extend_stage
               | let_stage
               | top_stage
               | timeseries_stage ;
```

### Stage Forms

| Stage | Keywords / Aliases | Syntax |
| --- | --- | --- |
| Binding | `let` | `let <ident> "=" <expr>` (leading before `from` with optional `;`, or piped inside a pipeline) |
| Source | `from` | `from <source>` (`events`, `traces`, `incidents`, or declared table name) |
| Filter | `where` | `where <expr>` |
| Summarize | `summarize` | `summarize <agg_item> ("," <agg_item>)* [ "by" <expr_list> ]` |
| Sort | `sort`, `order` | `sort [by] <expr> [asc\|desc] [nulls first\|last] ("," <expr> [asc\|desc] [nulls first\|last])*` (default order: `desc`; default nulls: `nulls last`; `ascending`/`descending` also accepted) |
| Limit | `limit`, `take` | `limit <non_negative_int>` |
| Offset | `offset`, `skip` | `offset <non_negative_int>` |
| Distinct | `distinct` | `distinct <expr_list>` |
| Project | `project`, `select` | `project <project_item> ("," <project_item>)*` where `<project_item> = [ <ident> "=" ] <expr>` |
| Project Away | `project-away` | `project-away <ident> ("," <ident>)*` |
| Project Rename | `project-rename` | `project-rename <ident> "=" <ident> ("," <ident> "=" <ident>)*` |
| Extend | `extend` | `extend <ident> "=" <expr> ("," <ident> "=" <expr>)*` |
| Top | `top` | `top <non_negative_int> [asc\|desc] [nulls first\|last] "by" <expr_list> [asc\|desc] [nulls first\|last]` (default order: `desc`; default nulls: `nulls last`) |
| Timeseries | `timeseries`, `time_series` | `timeseries <duration>` |

### Aggregation Syntax

Inside `summarize`, each aggregation item supports either a leading or trailing alias:

```ebnf
agg_item       = [ ident "=" ] agg_call [ "as" ident ] ;

agg_call       = "count" "(" [ expr ] ")"
               | "countif" "(" expr ")"
               | ( "sum" | "avg" | "average" | "min" | "max"
                 | "p50" | "median" | "p95" | "p99"
                 | "dcount" | "first" | "last" ) "(" expr ")"
               | ( "sumif" | "arg_min" | "arg_max" ) "(" expr "," expr ")"
               | ( "percentile" | "quantile" ) "(" expr "," number ")"
               | "histogram" "(" expr "," positive_int ")" ;
```

For `percentile(expr, p)` / `quantile(expr, p)`, `p` must be a numeric literal in the inclusive range `0..=100`. For `histogram(expr, buckets)`, `buckets` must be a positive integer literal.

## 3. Expressions and Operator Precedence

From lowest to highest precedence:

1. **Logical OR**: `or`, `||` (left-associative)
2. **Logical AND**: `and`, `&&` (left-associative)
3. **Logical NOT**: `not <comparison>` (prefix)
4. **Comparison and membership** (non-associative):
   - Equality and ordering: `=`, `!=`, `>`, `<`, `>=`, `<=`
   - String matching: `contains` (`contain`), `has`, `startswith` (`starts_with`), `endswith` (`ends_with`), `=~` (like), `!~` (not like)
   - Regular expressions: `matches` (`match`), `not matches`
   - Membership: `in (<expr_list>)`, `not in (<expr_list>)`
   - Range: `between <additive> and <additive>`, `not between <additive> and <additive>`
5. **Additive**: `+`, `-` (left-associative)
6. **Multiplicative**: `*`, `/`, `%` (left-associative)
7. **Unary**: `- <primary>`
8. **Primary**: literals, `$parameter`, `*` wildcard, `ident ('.' ident)*`, function call `ident "(" [ expr_list ] ")"`, parenthesized `"(" expr ")"`

## 4. Parser Recursion Limit

To prevent stack exhaustion on adversarial inputs, `Parser` bounds expression nesting depth (parentheses and function calls) to `DEFAULT_MAX_DEPTH = 128` (`src/parser.rs`). Exceeding the configured depth returns `LqlError::RecursionLimitExceeded` with diagnostic code `LQL004`.

Callers using the Rust library can override the budget via `parse_with_max_depth`, `parse_spanned_with_max_depth`, `parse_with_node_spans_and_max_depth`, `parse_diagnostics_with_max_depth`, or `Parser::with_max_depth`. All CLI, JSON-RPC, and WASM entry points use `DEFAULT_MAX_DEPTH`.

## 5. Planned Grammar Extensions (Not Yet Shipped in `0.5.1`)

The following syntax appears in [`PLAN.md`](../PLAN.md) as planned future work and is **not** accepted by the `0.5.1` parser:

- `union` / `union all`, `join`, and window functions (`partition by` / `order by` / frames)
- Bracket indexing syntax such as `attrs["region"]` (use dotted `attrs.region` or `get(attrs, "region")` in `0.5.1`)
