use serde::Serialize;
use tsrs_ast::{Kind, Node, SourceFile, get_source_file_of_node};
use tsrs_core::P;
use tsrs_scanner::{
    Scanner, get_leading_comment_ranges, get_text_of_jsdoc_comment,
    get_text_of_node_from_source_text, get_trailing_comment_ranges,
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
    pub tags: Vec<DocumentationTag>,
    pub inline_tags: Vec<DocumentationInlineTag>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentationTag {
    name: String,
    content: String,
    raw_text: String,
    location: DiagnosticLocation,
    #[serde(flatten)]
    parameter: Option<DocumentationParameter>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DocumentationParameter {
    parameter_name: String,
    description: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentationInlineTag {
    name: String,
    raw_text: String,
    location: DiagnosticLocation,
}

fn inline_tag(
    file: P<SourceFile>,
    relative_file: &str,
    name: &str,
    start: u32,
    end: u32,
) -> DocumentationInlineTag {
    DocumentationInlineTag {
        name: name.to_owned(),
        raw_text: slice_source_text(file, start, end),
        location: span_location(file, relative_file, start, end),
    }
}

// The compiler keeps inheritDoc in a JSDocText node. Only braces in prose can open a
// marker; those inside code examples must remain literal.
fn inherit_doc_ranges(text: &'static str) -> Vec<(u32, u32)> {
    let mut ranges = Vec::new();
    if !text.contains("{@inheritDoc") {
        return ranges;
    }
    let mut scanner = Scanner::new();
    scanner.set_text(text);
    let mut code_ticks = 0;
    loop {
        match scanner.scan_jsdoc_comment_text_token(code_ticks > 0) {
            Kind::EndOfFile => return ranges,
            Kind::BacktickToken => {
                let start = scanner.token_start();
                let ticks = text[start as usize..]
                    .bytes()
                    .take_while(|&b| b == b'`')
                    .count();
                let ticks = u32::try_from(ticks).expect("source offsets fit in u32");
                scanner.reset_pos(start + ticks);
                if code_ticks == 0 {
                    code_ticks = ticks;
                } else if code_ticks == ticks {
                    code_ticks = 0;
                }
            }
            Kind::OpenBraceToken if code_ticks == 0 => {
                let start = scanner.token_start();
                let marker = &text[start as usize..];
                if let Some(rest) = marker.strip_prefix("{@inheritDoc")
                    && (rest.starts_with('}') || rest.starts_with(char::is_whitespace))
                    && let Some((content, _)) = rest.split_once('}')
                    && !content.contains('{')
                {
                    let end = start
                        + u32::try_from("{@inheritDoc".len() + content.len() + 1)
                            .expect("source offsets fit in u32");
                    ranges.push((start, end));
                    scanner.reset_pos(end);
                }
            }
            _ => {}
        }
    }
}

fn inline_tags(
    file: P<SourceFile>,
    relative_file: &str,
    doc: P<Node>,
) -> Vec<DocumentationInlineTag> {
    let mut tags = Vec::new();
    for &part in doc.comments() {
        let (Some(start), Some(end)) = (part.pos().source_offset(), part.end().source_offset())
        else {
            continue;
        };
        let name = match part.kind() {
            Kind::JSDocLink => "link",
            Kind::JSDocLinkPlain => "linkplain",
            Kind::JSDocLinkCode => "linkcode",
            Kind::JSDocText => {
                let raw = &file.text()[start as usize..end as usize];
                for (from, to) in inherit_doc_ranges(raw) {
                    tags.push(inline_tag(
                        file,
                        relative_file,
                        "inheritDoc",
                        start + from,
                        start + to,
                    ));
                }
                continue;
            }
            _ => continue,
        };
        tags.push(inline_tag(file, relative_file, name, start, end));
    }
    tags
}

fn block_tag(file: P<SourceFile>, relative_file: &str, tag: P<Node>) -> Option<DocumentationTag> {
    let start = tag.pos().source_offset()?;
    let end = tag.end().source_offset()?;
    let source = file.text().get(start as usize..end as usize)?;
    // The parser can consume the next line's indentation and comment margin before stopping.
    let mut raw = source.trim_end();
    while let Some((body, margin)) = raw.rsplit_once(['\n', '\r']) {
        if margin.trim() != "*" {
            break;
        }
        raw = body.trim_end();
    }
    let end = start + u32::try_from(raw.len()).ok()?;
    let name = tag.tag_name();
    let content = file
        .text()
        .get(name.end().source_offset()? as usize..end as usize)?;
    let parameter = (tag.kind() == Kind::JSDocParameterTag).then(|| {
        let param = tag.as_jsdoc_parameter_or_property_tag();
        let comment = get_text_of_jsdoc_comment(param.comment());
        let description = comment.trim();
        let description = description
            .strip_prefix('-')
            .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
            .unwrap_or(description)
            .trim_start()
            .to_owned();
        DocumentationParameter {
            parameter_name: get_text_of_node_from_source_text(file.text(), param.name(), false),
            description,
        }
    });
    Some(DocumentationTag {
        parameter,
        name: name.text().to_owned(),
        content: content.trim().to_owned(),
        raw_text: raw.to_owned(),
        location: span_location(file, relative_file, start, end),
    })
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
                    inline_tags: inline_tags(file, &relative_file, *doc),
                    tags: doc
                        .as_jsdoc()
                        .tags()
                        .into_iter()
                        .flat_map(|tags| tags.nodes())
                        .filter_map(|&tag| block_tag(file, &relative_file, tag))
                        .collect(),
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
