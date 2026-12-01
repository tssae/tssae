use serde::Serialize;
use tsrs_ast::{Kind, get_source_file_of_node};
use tsrs_scanner::{
    get_leading_comment_ranges, get_text_of_jsdoc_comment, get_trailing_comment_ranges,
};
use tssae_common::DiagnosticLocation;

use crate::{
    BoundaryNode,
    syntax_view::{relative_to_cwd, slice_source_text, span_location},
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentationBlock {
    pub raw_text: String,
    pub description: String,
    pub location: DiagnosticLocation,
}

impl BoundaryNode {
    /// Reads only the documentation attached to this syntax node by the compiler.
    #[must_use]
    pub fn documentation(self, cwd: &str) -> Vec<DocumentationBlock> {
        let Some(file) = get_source_file_of_node(self.0) else {
            return Vec::new();
        };
        let relative_file = relative_to_cwd(cwd, file.file_name());
        self.0
            .jsdoc(Some(file.get()))
            .iter()
            .filter_map(|doc| {
                let full_start = doc.pos().source_offset()?;
                let end = doc.end().source_offset()?;
                // A JSDoc node starts at its leading trivia, which can include ordinary comments.
                // Its end uniquely identifies its own comment token in that trivia.
                let range = get_leading_comment_ranges(file.text(), full_start)
                    .chain(get_trailing_comment_ranges(file.text(), full_start))
                    .find(|range| range.end() == end)?;
                let start = range.pos();
                Some(DocumentationBlock {
                    raw_text: slice_source_text(file, start, end),
                    description: get_text_of_jsdoc_comment(Some(doc.as_jsdoc().comment())),
                    location: span_location(file, &relative_file, start, end),
                })
            })
            .collect()
    }

    /// A sole named variable may use its statement's documentation when it has none of its own.
    #[must_use]
    pub fn declaration_documentation(self, cwd: &str) -> Vec<DocumentationBlock> {
        let node = self.0;
        if node.kind() == Kind::VariableDeclaration
            && node.as_variable_declaration().name().kind() == Kind::Identifier
            && node.jsdoc(None).is_empty()
            && let Some(list) = node.parent()
            && list.kind() == Kind::VariableDeclarationList
            && let [_] = list.as_variable_declaration_list().declarations().nodes()
            && let Some(statement) = list.parent()
            && statement.kind() == Kind::VariableStatement
        {
            return Self(statement).documentation(cwd);
        }
        self.documentation(cwd)
    }
}
