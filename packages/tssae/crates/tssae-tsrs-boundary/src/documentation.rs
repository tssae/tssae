use serde::Serialize;
use tsrs_ast::{Kind, Node, SourceFile, get_source_file_of_node, is_jsdoc_tag};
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

fn is_escaped_brace(text: &str, offset: usize) -> bool {
    let backslashes = text.as_bytes()[..offset]
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'\\')
        .count();
    backslashes % 2 == 1
}

// The compiler splits scoped inheritDoc targets at '@' and links at the first newline.
// Scan the attached comment so a complete marker owns its contents in both cases.
fn description_inline_tags(
    file: P<SourceFile>,
    relative_file: &str,
    start: u32,
    end: u32,
    block_tags: &mut &[(u32, P<Node>)],
) -> Vec<DocumentationInlineTag> {
    let text = &file.text()[start as usize..end as usize];
    let mut tags = Vec::new();
    if !text.contains("{@") {
        return tags;
    }
    let mut scanner = Scanner::new();
    scanner.set_text(text);
    let mut code_ticks = 0;
    loop {
        let kind = scanner.scan_jsdoc_comment_text_token(code_ticks > 0);
        let pos = scanner.token_start();
        if block_tags
            .first()
            .is_some_and(|(offset, _)| *offset <= start + pos)
        {
            return tags;
        }
        match kind {
            Kind::EndOfFile => return tags,
            Kind::BacktickToken => {
                let ticks = text[pos as usize..]
                    .bytes()
                    .take_while(|&b| b == b'`')
                    .count();
                let ticks = u32::try_from(ticks).expect("source offsets fit in u32");
                scanner.reset_pos(pos + ticks);
                if code_ticks == 0 {
                    code_ticks = ticks;
                } else if code_ticks == ticks {
                    code_ticks = 0;
                }
            }
            Kind::OpenBraceToken if code_ticks == 0 && !is_escaped_brace(text, pos as usize) => {
                let Some(marker) = text[pos as usize..].strip_prefix("{@") else {
                    continue;
                };
                let name_end = marker
                    .find(|c: char| !c.is_ascii_alphabetic())
                    .unwrap_or(marker.len());
                let (name, rest) = marker.split_at(name_end);
                if matches!(name, "inheritDoc" | "link" | "linkplain" | "linkcode")
                    && (rest.starts_with('}') || rest.starts_with(char::is_whitespace))
                    && let Some((close, "}")) = rest
                        .match_indices(['{', '}'])
                        .find(|&(pos, _)| !is_escaped_brace(rest, pos))
                {
                    let marker_end = pos
                        + u32::try_from(2 + name.len() + close + 1)
                            .expect("source offsets fit in u32");
                    tags.push(inline_tag(
                        file,
                        relative_file,
                        name,
                        start + pos,
                        start + marker_end,
                    ));
                    // A block tag parsed inside this marker (e.g. @scope) is part of its text.
                    let skipped =
                        block_tags.partition_point(|(offset, _)| *offset < start + marker_end);
                    *block_tags = &block_tags[skipped..];
                    scanner.reset_pos(marker_end);
                }
            }
            _ => {}
        }
    }
}

fn push_prose(text: &mut String, raw: &str) {
    for (index, line) in raw.split_inclusive(['\r', '\n']).enumerate() {
        let content = if index > 0
            && let Some(body) = line.trim_start_matches([' ', '\t']).strip_prefix('*')
        {
            body.strip_prefix(' ').unwrap_or(body)
        } else {
            line
        };
        text.push_str(content);
    }
}

fn authored_text(
    file: P<SourceFile>,
    mut start: u32,
    end: u32,
    markers: &[DocumentationInlineTag],
) -> String {
    let source = file.text();
    let mut text = String::new();
    for marker in markers {
        push_prose(
            &mut text,
            &source[start as usize..marker.location.start as usize],
        );
        text.push_str(&marker.raw_text);
        start = marker.location.end;
    }
    push_prose(&mut text, &source[start as usize..end as usize]);
    text.trim().to_owned()
}

// Object parameter types and callback signatures can own further authored tags.
fn collect_block_tags(node: P<Node>, tags: &mut Vec<(u32, P<Node>)>) {
    if is_jsdoc_tag(node)
        && let Some(pos) = node.pos().source_offset()
    {
        tags.push((pos, node));
    }
    node.for_each_child(&mut |child| {
        collect_block_tags(child, tags);
        false
    });
}

fn block_tag(
    file: P<SourceFile>,
    relative_file: &str,
    tag: P<Node>,
    limit: u32,
) -> Option<DocumentationTag> {
    let start = tag.pos().source_offset()?;
    let end = tag.end().source_offset()?.min(limit);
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
    let content = authored_text(file, name.end().source_offset()?.min(end), end, &[]);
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
        content,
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
                let mut tags = Vec::new();
                collect_block_tags(*doc, &mut tags);
                tags.sort_unstable_by_key(|&(pos, _)| pos);
                let body_end = if file.text()[start as usize..end as usize].ends_with("*/") {
                    end - 2
                } else {
                    end
                };
                let body_start = (start + 3).min(body_end);
                let mut block_tags = tags.as_slice();
                let markers = description_inline_tags(
                    file,
                    &relative_file,
                    body_start,
                    body_end,
                    &mut block_tags,
                );
                let description_end = block_tags.first().map_or(body_end, |&(pos, _)| pos);
                let description = if block_tags.len() == tags.len() {
                    get_text_of_jsdoc_comment(Some(doc.as_jsdoc().comment()))
                } else {
                    authored_text(file, body_start, description_end, &markers)
                };
                Some(DocumentationBlock {
                    raw_text: slice_source_text(file, start, end),
                    description,
                    location: span_location(file, &relative_file, start, end),
                    inline_tags: markers,
                    tags: block_tags
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &(_, tag))| {
                            let limit = block_tags.get(i + 1).map_or(body_end, |&(pos, _)| pos);
                            block_tag(file, &relative_file, tag, limit)
                        })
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
