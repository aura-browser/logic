//! Compile pipeline for a page: AuraUI → TypeLua → Lua 5.4.
//!
//! Type checking is done by the real TypeLua compiler (via `aura-tlua`).
//! Every diagnostic is mapped back to `.aui` source coordinates so authors
//! see `line:column` in the file they actually wrote.

use aura_aui as aui;
use serde::{Deserialize, Serialize};

/// Hard cap on a single AuraUI document (compressed responses are capped
/// separately by the network layer before decompression).
pub const MAX_DOCUMENT_BYTES: usize = 2 * 1024 * 1024;

/// One compile diagnostic in `.aui` coordinates.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PageDiag {
    pub line: u32,
    pub column: u32,
    pub code: String,
    pub message: String,
}

/// A page that passed AuraUI parsing and TypeLua type checking.
#[derive(Clone, Debug)]
pub struct CompiledPage {
    /// Type-erased Lua 5.4 source.
    pub lua: String,
    /// The intermediate typed Lua (useful for tests / diagnostics).
    pub tlua_source: String,
}

/// Compile an `.aui` document. On failure every diagnostic is returned in
/// `.aui` coordinates.
pub fn compile_document(source: &str) -> Result<CompiledPage, Vec<PageDiag>> {
    if source.len() > MAX_DOCUMENT_BYTES {
        return Err(vec![PageDiag {
            line: 1,
            column: 1,
            code: "AUI0001".into(),
            message: format!(
                "document is too large ({} bytes; limit {} bytes)",
                source.len(),
                MAX_DOCUMENT_BYTES
            ),
        }]);
    }
    let compiled = match aui::compile(source) {
        Ok(c) => c,
        Err(errors) => {
            return Err(errors
                .into_iter()
                .map(|e| PageDiag {
                    line: e.line,
                    column: e.column,
                    code: "AUI".into(),
                    message: e.message,
                })
                .collect())
        }
    };
    let out = aura_tlua::compile(&compiled.tlua_source, "page.tl");
    let mut diags: Vec<PageDiag> = out
        .diags
        .iter()
        .filter(|d| d.is_error())
        .map(|d| PageDiag {
            line: aui::map_line(&compiled, d.line),
            column: d.column,
            code: d.code.clone(),
            message: d.message.clone(),
        })
        .collect();
    if !out.ok && diags.is_empty() {
        diags.push(PageDiag {
            line: 1,
            column: 1,
            code: "TL9001".into(),
            message: "TypeLua reported an error without diagnostics".into(),
        });
    }
    if !diags.is_empty() {
        return Err(diags);
    }
    Ok(CompiledPage {
        lua: out.lua,
        tlua_source: compiled.tlua_source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_valid_page() {
        let page = compile_document(
            "Page(title: \"Hi\") {\n  Column(padding: 24, gap: 8) {\n    Text(\"Count: ${n}\", size: 20)\n  }\n}\nscript {\n  local n: integer = 3\n}\n",
        )
        .unwrap();
        assert!(page.lua.contains("__aui_render"));
        assert!(!page.lua.contains("integer"));
    }

    #[test]
    fn maps_type_errors_to_aui_lines() {
        let errs = compile_document(
            "Page(title: \"T\") {\n  Text(\"ok\")\n}\n\nscript {\n  local x: number = \"oops\"\n}\n",
        )
        .unwrap_err();
        let e = errs
            .iter()
            .find(|e| e.code.starts_with("TL3"))
            .expect("type error");
        assert_eq!(e.line, 6, "diag should point at the script line: {e:?}");
    }

    #[test]
    fn reports_view_errors_in_aui_coordinates() {
        let errs = compile_document("Page {\n  Text(\"x\", size: 12px)\n}").unwrap_err();
        assert_eq!(errs[0].line, 2);
        assert_eq!(errs[0].code, "AUI");
        let errs = compile_document("Page {\n  Nope()\n}").unwrap_err();
        assert_eq!(errs[0].line, 2);
        assert!(errs[0].message.contains("unknown widget"));
    }

    #[test]
    fn rejects_oversized_documents() {
        let big = "x".repeat(MAX_DOCUMENT_BYTES + 1);
        let errs = compile_document(&big).unwrap_err();
        assert_eq!(errs[0].code, "AUI0001");
    }
}
