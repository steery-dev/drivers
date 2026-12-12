//! JSON with comments, as Gemini CLI reads its configuration: JSON with `//` and `/* */`
//! comments and trailing commas, nothing looser.

use std::path::Path;

use jsonc_parser::ParseOptions;
use serde_json::Value;

/// A JSON-with-comments file, a leading byte-order mark allowed. None where it is missing or
/// no such JSON.
pub(crate) fn jsonc(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let options = ParseOptions {
        allow_comments: true,
        allow_trailing_commas: true,
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
    };
    jsonc_parser::parse_to_serde_value(text.strip_prefix('\u{feff}').unwrap_or(&text), &options)
        .ok()
}
