//! Pure `pulldown-cmark` Markdown renderer for modern terminals.
//!
//! Emits 24-bit TrueColor styling, rounded Unicode tables, OSC 8 clickable links,
//! task lists, dark fenced code blocks, and Kitty Graphics inline image slots.

use crate::ansi::{
    BOLD, C_BORDER, C_CODE_BG, C_CODE_INLINE, C_CYAN, C_GREEN, C_H1, C_H2, C_H3, C_MUTED,
    C_QUOTE_BAR, DIM, ITALIC, RST, STRIKE, bg_rgb, fg_rgb, fit_ansi, osc8, pad_ansi, strip_ansi,
    styled_width, ul_dotted_rgb, wrap_ansi_line,
};
use crate::kitty::{CellMetrics, ImageDims, ImagePlacement, calc_cell_box, calc_diagram_cell_box};
use crate::target::{Target, TargetKind, scan_bare_linear_ids, scan_urls};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::collections::BTreeSet;

/// Current download/decode state of an inline image as known to the pure renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageSlot {
    Loading,
    Ready(ImageDims),
    Failed,
}

/// Output of rendering a Markdown document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RenderedMarkdown {
    pub lines: Vec<String>,
    pub placements: Vec<ImagePlacement>,
    pub referenced_images: Vec<String>,
    pub mermaid_blocks: Vec<(String, String)>,
}

/// Deterministic synthetic cache key for a Mermaid diagram source block.
///
/// Uses 128-bit FNV-1a so identical diagrams share a single rendered PNG
/// without embedding the full diagram source into every `ImagePlacement` key.
#[must_use]
pub fn mermaid_cache_key(source: &str) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET_BASIS;
    for &b in source.as_bytes() {
        hash ^= u128::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("mermaid://{hash:032x}")
}

/// Rendering parameters for `render_markdown`.
#[derive(Debug, Clone, Copy)]
pub struct MarkdownOpts<'a> {
    pub width: usize,
    pub linear_workspace: &'a str,
    pub indent: &'a str,
    pub ignored_prefixes: &'a BTreeSet<String>,
    pub show_images: bool,
    pub cell: CellMetrics,
    pub image_base_dir: Option<&'a str>,
    pub max_diagram_rows: u16,
    pub mermaid_cache_dir: Option<&'a str>,
}

/// Render Markdown into styled terminal lines plus Kitty image placements.
#[must_use]
pub fn render_markdown<F>(md: &str, opts: MarkdownOpts<'_>, image_lookup: F) -> RenderedMarkdown
where
    F: Fn(&str) -> ImageSlot,
{
    let indent_w = styled_width(opts.indent);
    let eff_w = opts.width.saturating_sub(indent_w).max(20);
    let md_opts =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(md, md_opts);

    let mut out = RenderedMarkdown::default();
    let mut state = MdState::new(opts, eff_w, indent_w);

    for event in parser {
        state.handle_event(event, &image_lookup, &mut out);
    }
    state.flush_inline(&mut out);

    // Trim trailing blank / indent-only lines for cleaner card composition.
    while out
        .lines
        .last()
        .is_some_and(|l| l == opts.indent || strip_ansi(l).trim().is_empty())
    {
        out.lines.pop();
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MermaidRenderOutcome {
    Placed,
    Loading,
    Failed,
}

struct MdState<'a> {
    eff_w: usize,
    indent: &'a str,
    indent_w: usize,
    ws: &'a str,
    ignored_prefixes: &'a BTreeSet<String>,
    show_images: bool,
    cell: CellMetrics,
    image_base_dir: Option<&'a str>,
    max_diagram_rows: u16,
    mermaid_cache_dir: Option<&'a str>,

    inline_buf: String,
    bold: bool,
    italic: bool,
    strike: bool,
    link_url: Option<String>,
    link_text: String,
    image_url: Option<String>,
    image_alt: String,

    heading_level: Option<HeadingLevel>,
    in_code_block: bool,
    code_lang: String,
    code_buf: String,

    blockquote_depth: usize,
    list_stack: Vec<Option<u64>>,
    item_pending_prefix: Option<String>,

    in_table: bool,
    table_rows: Vec<Vec<String>>,
    cur_row: Vec<String>,
    in_cell: bool,
}

impl<'a> MdState<'a> {
    fn new(opts: MarkdownOpts<'a>, eff_w: usize, indent_w: usize) -> Self {
        Self {
            eff_w,
            indent: opts.indent,
            indent_w,
            ws: opts.linear_workspace,
            ignored_prefixes: opts.ignored_prefixes,
            show_images: opts.show_images,
            cell: opts.cell,
            image_base_dir: opts.image_base_dir,
            max_diagram_rows: opts.max_diagram_rows,
            mermaid_cache_dir: opts.mermaid_cache_dir,
            inline_buf: String::new(),
            bold: false,
            italic: false,
            strike: false,
            link_url: None,
            link_text: String::new(),
            image_url: None,
            image_alt: String::new(),
            heading_level: None,
            in_code_block: false,
            code_lang: String::new(),
            code_buf: String::new(),
            blockquote_depth: 0,
            list_stack: Vec::new(),
            item_pending_prefix: None,
            in_table: false,
            table_rows: Vec::new(),
            cur_row: Vec::new(),
            in_cell: false,
        }
    }

    fn handle_event<F>(&mut self, event: Event<'_>, image_lookup: &F, out: &mut RenderedMarkdown)
    where
        F: Fn(&str) -> ImageSlot,
    {
        match event {
            Event::Start(tag) => self.start_tag(tag, out),
            Event::End(tag) => self.end_tag(tag, image_lookup, out),
            Event::Text(text) => self.push_text(&text),
            Event::Code(code) => {
                let styled = format!("{C_CODE_INLINE} {code} {RST}");
                self.push_styled_inline(&styled);
            }
            Event::SoftBreak => self.push_styled_inline(" "),
            Event::HardBreak => {
                if !self.in_cell {
                    self.flush_inline(out);
                } else {
                    self.inline_buf.push(' ');
                }
            }
            Event::Rule => {
                self.flush_inline(out);
                out.lines.push(format!(
                    "{}{C_BORDER}{}{RST}",
                    self.indent,
                    "─".repeat(self.eff_w)
                ));
                out.lines.push(self.indent.to_owned());
            }
            Event::TaskListMarker(checked) => {
                let lead = "  ".repeat(self.list_stack.len().saturating_sub(1).min(3));
                let icon = if checked {
                    format!("{C_GREEN}☑{RST} ")
                } else {
                    format!("{C_MUTED}☐{RST} ")
                };
                self.item_pending_prefix = Some(format!("{lead}{icon}"));
                if checked {
                    self.strike = true;
                }
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                let trimmed = html.trim();
                // Skip HTML comments like <!-- ... -->
                if trimmed.starts_with("<!--") && trimmed.ends_with("-->") {
                    return;
                }
                if let Some(src) = extract_html_img_src(trimmed) {
                    self.emit_image(src, "image", image_lookup, out);
                }
            }
            Event::FootnoteReference(_) | Event::InlineMath(_) | Event::DisplayMath(_) => {}
        }
    }

    fn start_tag(&mut self, tag: Tag<'_>, out: &mut RenderedMarkdown) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { level, .. } => {
                self.flush_inline(out);
                self.heading_level = Some(level);
            }
            Tag::BlockQuote(_) => {
                self.flush_inline(out);
                self.blockquote_depth += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline(out);
                self.in_code_block = true;
                self.code_lang = match kind {
                    CodeBlockKind::Fenced(lang) => lang.trim().to_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code_buf.clear();
            }
            Tag::List(start) => {
                self.flush_inline(out);
                self.list_stack.push(start);
            }
            Tag::Item => {
                self.flush_inline(out);
                let depth = self.list_stack.len().saturating_sub(1).min(3);
                let lead = "  ".repeat(depth);
                let prefix = match self.list_stack.last_mut() {
                    Some(Some(num)) => {
                        let p = format!("{lead}{C_CYAN}{num}.{RST} ");
                        *num += 1;
                        p
                    }
                    _ => format!("{lead}{C_CYAN}•{RST} "),
                };
                self.item_pending_prefix = Some(prefix);
            }
            Tag::Table(_) => {
                self.flush_inline(out);
                self.in_table = true;
                self.table_rows.clear();
            }
            Tag::TableHead | Tag::TableRow => {
                self.cur_row.clear();
            }
            Tag::TableCell => {
                self.in_cell = true;
                self.inline_buf.clear();
            }
            Tag::Emphasis => self.italic = true,
            Tag::Strong => self.bold = true,
            Tag::Strikethrough => self.strike = true,
            Tag::Link { dest_url, .. } => {
                self.link_url = Some(dest_url.into_string());
                self.link_text.clear();
            }
            Tag::Image { dest_url, .. } => {
                self.image_url = Some(dest_url.into_string());
                self.image_alt.clear();
            }
            _ => {}
        }
    }

    fn end_tag<F>(&mut self, tag: TagEnd, image_lookup: &F, out: &mut RenderedMarkdown)
    where
        F: Fn(&str) -> ImageSlot,
    {
        match tag {
            TagEnd::Paragraph => {
                self.flush_inline(out);
                if self.list_stack.is_empty() {
                    out.lines.push(self.indent.to_owned());
                }
            }
            TagEnd::Heading(_) => {
                let txt = core::mem::take(&mut self.inline_buf);
                let lvl = self.heading_level.take().unwrap_or(HeadingLevel::H3);
                if !txt.trim().is_empty() {
                    match lvl {
                        HeadingLevel::H1 => {
                            let styled = format!("{C_H1}{txt}{RST}");
                            let wrapped = wrap_ansi_line(&styled, self.eff_w);
                            let max_line_w =
                                wrapped.iter().map(|l| styled_width(l)).max().unwrap_or(0);
                            for wl in wrapped {
                                out.lines.push(format!("{}{wl}", self.indent));
                            }
                            let bar_len = (max_line_w + 2).clamp(12.min(self.eff_w), self.eff_w);
                            out.lines.push(format!(
                                "{}{C_BORDER}{}{RST}",
                                self.indent,
                                "━".repeat(bar_len)
                            ));
                        }
                        HeadingLevel::H2 => {
                            let styled = format!("{C_H2}{txt}{RST}");
                            let w = self.eff_w.saturating_sub(2).max(8);
                            for (i, wl) in wrap_ansi_line(&styled, w).into_iter().enumerate() {
                                let pfx = if i == 0 {
                                    format!("{C_H2}▌ {RST}")
                                } else {
                                    "  ".to_owned()
                                };
                                out.lines.push(format!("{}{pfx}{wl}", self.indent));
                            }
                        }
                        _ => {
                            let styled = format!("{C_H3}{txt}{RST}");
                            let w = self.eff_w.saturating_sub(2).max(8);
                            for (i, wl) in wrap_ansi_line(&styled, w).into_iter().enumerate() {
                                let pfx = if i == 0 {
                                    format!("{C_H3}▪ {RST}")
                                } else {
                                    "  ".to_owned()
                                };
                                out.lines.push(format!("{}{pfx}{wl}", self.indent));
                            }
                        }
                    }
                    out.lines.push(self.indent.to_owned());
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush_inline(out);
                self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
                out.lines.push(self.indent.to_owned());
            }
            TagEnd::CodeBlock => {
                self.in_code_block = false;
                let code_text = core::mem::take(&mut self.code_buf);
                let is_mermaid = self
                    .code_lang
                    .split_whitespace()
                    .next()
                    .is_some_and(|w| w.eq_ignore_ascii_case("mermaid"));
                let trimmed_mermaid = code_text.trim();
                let mut mermaid_loading = false;
                if is_mermaid && self.show_images && !trimmed_mermaid.is_empty() {
                    match self.emit_mermaid(trimmed_mermaid, image_lookup, out) {
                        MermaidRenderOutcome::Placed => return,
                        MermaidRenderOutcome::Loading => mermaid_loading = true,
                        MermaidRenderOutcome::Failed => {}
                    }
                }
                let lang = if self.code_lang.is_empty() {
                    "code"
                } else {
                    self.code_lang.as_str()
                };
                let hdr = if mermaid_loading {
                    format!("{C_CODE_BG}{C_MUTED} ▎ {lang} (rendering…) ")
                } else {
                    format!("{C_CODE_BG}{C_MUTED} ▎ {lang} ")
                };
                out.lines.push(format!(
                    "{}{}{RST}",
                    self.indent,
                    pad_ansi(&hdr, self.eff_w, C_CODE_BG)
                ));
                let code_w = self.eff_w.saturating_sub(4).max(12);
                let code_lines: Vec<&str> = code_text.trim_end_matches('\n').split('\n').collect();
                for cl in code_lines {
                    for wl in wrap_ansi_line(cl, code_w) {
                        let styled = format!(
                            "{C_CODE_BG}{C_BORDER} ▎ {RST}{C_CODE_BG}{}{wl}",
                            fg_rgb(216, 222, 233)
                        );
                        out.lines.push(format!(
                            "{}{}{RST}",
                            self.indent,
                            pad_ansi(&styled, self.eff_w, C_CODE_BG)
                        ));
                    }
                }
                out.lines.push(format!(
                    "{}{}{RST}",
                    self.indent,
                    pad_ansi(&format!("{C_CODE_BG} "), self.eff_w, C_CODE_BG)
                ));
                out.lines.push(self.indent.to_owned());
            }
            TagEnd::List(_) => {
                self.flush_inline(out);
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    out.lines.push(self.indent.to_owned());
                }
            }
            TagEnd::Item => {
                self.flush_inline(out);
                self.strike = false;
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                let row = core::mem::take(&mut self.cur_row);
                if !row.is_empty() {
                    self.table_rows.push(row);
                }
            }
            TagEnd::TableCell => {
                self.in_cell = false;
                let cell_txt = core::mem::take(&mut self.inline_buf);
                self.cur_row.push(cell_txt.trim().to_owned());
            }
            TagEnd::Table => {
                self.in_table = false;
                let rows = core::mem::take(&mut self.table_rows);
                for tl in render_table(&rows, self.eff_w) {
                    out.lines.push(format!("{}{tl}", self.indent));
                }
                out.lines.push(self.indent.to_owned());
            }
            TagEnd::Emphasis => self.italic = false,
            TagEnd::Strong => self.bold = false,
            TagEnd::Strikethrough => self.strike = false,
            TagEnd::Link => {
                if let Some(url) = self.link_url.take() {
                    let label = core::mem::take(&mut self.link_text);
                    let display = if label.is_empty() { url.clone() } else { label };
                    self.inline_buf.push_str(&osc8(&url, &display, None));
                }
            }
            TagEnd::Image => {
                if let Some(url) = self.image_url.take() {
                    let alt = core::mem::take(&mut self.image_alt);
                    self.flush_inline(out);
                    self.emit_image(&url, &alt, image_lookup, out);
                }
            }
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        if self.in_code_block {
            self.code_buf.push_str(text);
            return;
        }
        if self.image_url.is_some() {
            self.image_alt.push_str(text);
            return;
        }
        if self.link_url.is_some() {
            self.link_text.push_str(text);
            return;
        }
        let linked = auto_link_plain_text(text, self.ws, self.ignored_prefixes);
        let styled = self.apply_inline_style(&linked);
        self.inline_buf.push_str(&styled);
    }

    fn push_styled_inline(&mut self, s: &str) {
        if self.image_url.is_some() {
            self.image_alt.push_str(&strip_ansi(s));
        } else if self.link_url.is_some() {
            self.link_text.push_str(&strip_ansi(s));
        } else {
            self.inline_buf.push_str(s);
        }
    }

    fn apply_inline_style(&self, text: &str) -> String {
        if !self.bold && !self.italic && !self.strike {
            return text.to_owned();
        }
        let mut prefix = String::new();
        if self.bold {
            prefix.push_str(BOLD);
            prefix.push_str(&fg_rgb(236, 239, 244));
        }
        if self.italic {
            prefix.push_str(ITALIC);
        }
        if self.strike {
            prefix.push_str(DIM);
            prefix.push_str(STRIKE);
        }
        format!("{prefix}{text}{RST}")
    }

    fn flush_inline(&mut self, out: &mut RenderedMarkdown) {
        if self.inline_buf.is_empty() && self.item_pending_prefix.is_none() {
            return;
        }
        let content = core::mem::take(&mut self.inline_buf);
        let item_prefix = self.item_pending_prefix.take();

        if self.blockquote_depth > 0 {
            let qbar = format!("{C_QUOTE_BAR}▎ {RST}").repeat(self.blockquote_depth.min(3));
            let qw = styled_width(&qbar);
            let styled = format!("{ITALIC}{}{content}{RST}", fg_rgb(185, 195, 212));
            for wl in wrap_ansi_line(&styled, self.eff_w.saturating_sub(qw).max(12)) {
                out.lines.push(format!("{}{qbar}{wl}", self.indent));
            }
            return;
        }

        if let Some(prefix) = item_prefix {
            let pw = styled_width(&prefix);
            let cont = " ".repeat(pw);
            let wlines = wrap_ansi_line(&content, self.eff_w.saturating_sub(pw).max(12));
            for (idx, wl) in wlines.into_iter().enumerate() {
                let p = if idx == 0 {
                    prefix.as_str()
                } else {
                    cont.as_str()
                };
                out.lines.push(format!("{}{p}{wl}", self.indent));
            }
            return;
        }

        if content.trim().is_empty() {
            return;
        }
        for wl in wrap_ansi_line(&content, self.eff_w) {
            out.lines.push(format!("{}{wl}", self.indent));
        }
    }

    /// Emit an inline Mermaid diagram slot via Kitty Graphics when ready.
    ///
    /// While loading (or when rendering failed), returns `Loading` / `Failed` so the
    /// caller renders the raw fenced `mermaid` code block until the rendered PNG
    /// replaces it.
    fn emit_mermaid<F>(
        &self,
        source: &str,
        image_lookup: &F,
        out: &mut RenderedMarkdown,
    ) -> MermaidRenderOutcome
    where
        F: Fn(&str) -> ImageSlot,
    {
        let key = mermaid_cache_key(source);
        if !out.mermaid_blocks.iter().any(|(k, _)| k == &key) {
            out.mermaid_blocks.push((key.clone(), source.to_owned()));
        }

        match image_lookup(&key) {
            ImageSlot::Ready(dims) => {
                let caption = if let (Some(dir), Some(hash)) =
                    (self.mermaid_cache_dir, key.strip_prefix("mermaid://"))
                {
                    let file_url = format!("file://{}/{hash}.png", dir.trim_end_matches('/'));
                    let style = format!("{C_MUTED}{ITALIC}{}", ul_dotted_rgb(136, 146, 166));
                    osc8(&file_url, "◈ Mermaid diagram", Some(&style))
                } else {
                    format!("{C_MUTED}{ITALIC}◈ Mermaid diagram{RST}")
                };
                for wl in wrap_ansi_line(&caption, self.eff_w) {
                    out.lines.push(format!("{}{wl}", self.indent));
                }
                let (img_c, img_r) = calc_diagram_cell_box(
                    dims,
                    self.cell,
                    self.eff_w.min(u16::MAX as usize) as u16,
                    self.max_diagram_rows.max(1),
                );
                let start_line = out.lines.len();
                out.placements.push(ImagePlacement {
                    url: key,
                    start_line,
                    cols: img_c,
                    rows: img_r,
                    col_offset: (self.indent_w + 1).min(u16::MAX as usize) as u16,
                    img_dims: dims,
                });
                for _ in 0..img_r {
                    out.lines.push(self.indent.to_owned());
                }
                out.lines.push(self.indent.to_owned());
                MermaidRenderOutcome::Placed
            }
            ImageSlot::Loading => MermaidRenderOutcome::Loading,
            ImageSlot::Failed => MermaidRenderOutcome::Failed,
        }
    }

    fn emit_image<F>(&self, url: &str, alt: &str, image_lookup: &F, out: &mut RenderedMarkdown)
    where
        F: Fn(&str) -> ImageSlot,
    {
        let resolved_url = if url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("file://")
        {
            url.to_owned()
        } else if url.starts_with('/') {
            format!("file://{url}")
        } else if let Some(base) = self.image_base_dir {
            if base.starts_with("http://") || base.starts_with("https://") {
                format!(
                    "{}/{}",
                    base.trim_end_matches('/'),
                    url.trim_start_matches("./")
                )
            } else {
                format!("file://{}", crate::target::normalize_join_path(base, url))
            }
        } else {
            return;
        };
        let url = resolved_url.as_str();
        if !out.referenced_images.iter().any(|u| u == url) {
            out.referenced_images.push(url.to_owned());
        }
        let label = format!(
            "🖼  {}",
            if alt.trim().is_empty() {
                "Image"
            } else {
                alt.trim()
            }
        );
        let style = format!("{C_MUTED}{ITALIC}{}", ul_dotted_rgb(136, 146, 166));
        for wl in wrap_ansi_line(&osc8(url, &label, Some(&style)), self.eff_w) {
            out.lines.push(format!("{}{wl}", self.indent));
        }

        if !self.show_images {
            return;
        }

        match image_lookup(url) {
            ImageSlot::Ready(dims) => {
                let (img_c, img_r) = calc_cell_box(
                    dims,
                    self.cell,
                    self.eff_w.min(u16::MAX as usize) as u16,
                    16,
                );
                let start_line = out.lines.len();
                out.placements.push(ImagePlacement {
                    url: url.to_owned(),
                    start_line,
                    cols: img_c,
                    rows: img_r,
                    col_offset: (self.indent_w + 1).min(u16::MAX as usize) as u16,
                    img_dims: dims,
                });
                for _ in 0..img_r {
                    out.lines.push(self.indent.to_owned());
                }
            }
            ImageSlot::Loading => {
                for wl in wrap_ansi_line(
                    &format!("{C_MUTED}   (loading inline image…){RST}"),
                    self.eff_w,
                ) {
                    out.lines.push(format!("{}{wl}", self.indent));
                }
            }
            ImageSlot::Failed => {
                for wl in wrap_ansi_line(
                    &format!("{C_MUTED}   (image preview unavailable — Cmd+click link above){RST}"),
                    self.eff_w,
                ) {
                    out.lines.push(format!("{}{wl}", self.indent));
                }
            }
        }
    }
}

/// Convert bare URLs and bare Linear IDs inside plain text into OSC 8 hyperlinks.
fn auto_link_plain_text(
    text: &str,
    linear_workspace: &str,
    ignored_prefixes: &BTreeSet<String>,
) -> String {
    let urls = scan_urls(text);
    if urls.is_empty() {
        return linkify_linear_ids(text, linear_workspace, ignored_prefixes);
    }
    let mut out = String::with_capacity(text.len() + 32);
    let mut cursor = 0usize;
    for u in urls {
        if let Some(rel) = text[cursor..].find(u) {
            let pos = cursor + rel;
            out.push_str(&linkify_linear_ids(
                &text[cursor..pos],
                linear_workspace,
                ignored_prefixes,
            ));
            let parsed = Target::parse(u, linear_workspace);
            let label = match (parsed.kind, parsed.number) {
                (TargetKind::GitHubPr | TargetKind::GitHubIssue, Some(n)) => {
                    format!("{}/{}#{n}", parsed.owner, parsed.repo)
                }
                (TargetKind::LinearIssue, _) => parsed.linear_id.clone(),
                _ => u.to_owned(),
            };
            out.push_str(&osc8(u, &label, None));
            cursor = pos + u.len();
        }
    }
    out.push_str(&linkify_linear_ids(
        &text[cursor..],
        linear_workspace,
        ignored_prefixes,
    ));
    out
}

fn linkify_linear_ids(
    text: &str,
    linear_workspace: &str,
    ignored_prefixes: &BTreeSet<String>,
) -> String {
    if linear_workspace.is_empty() {
        return text.to_owned();
    }
    let ids = scan_bare_linear_ids(text);
    if ids.is_empty() {
        return text.to_owned();
    }
    let style = format!("{BOLD}{C_CYAN}{}", ul_dotted_rgb(136, 192, 208));
    let mut out = String::with_capacity(text.len() + ids.len() * 32);
    let mut cursor = 0usize;
    for (prefix, num) in ids {
        if ignored_prefixes.contains(prefix) {
            continue;
        }
        let lid = format!("{prefix}-{num}");
        if let Some(rel) = text[cursor..].find(&lid) {
            let pos = cursor + rel;
            out.push_str(&text[cursor..pos]);
            let url = format!("https://linear.app/{linear_workspace}/issue/{lid}");
            out.push_str(&osc8(&url, &lid, Some(&style)));
            cursor = pos + lid.len();
        }
    }
    out.push_str(&text[cursor..]);
    out
}

fn extract_html_img_src(html: &str) -> Option<&str> {
    let lower = html.to_ascii_lowercase();
    if !lower.starts_with("<img") {
        return None;
    }
    let src_pos = lower.find("src=")?;
    let rest = &html[src_pos + 4..];
    let quote = rest.as_bytes().first().copied()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let inner = &rest[1..];
    let end = inner.find(char::from(quote))?;
    Some(&inner[..end])
}

/// Zero-allocation Markdown table column width allocator.
///
/// Writes allocated column widths into `out[..n]` (`n = nat_widths.len().min(out.len())`).
/// Proved with Kani: overflow-free, division-by-zero-free, every column `>= 2`, and
/// whenever `width >= n * 5 + 1`, `sum(out[..n]) + n * 3 + 1 <= width`.
pub fn compute_table_col_widths_into(
    nat_widths: &[usize],
    width: usize,
    out: &mut [usize],
) -> usize {
    let n = nat_widths.len().min(out.len());
    if n == 0 {
        return 0;
    }
    let border_overhead = n.saturating_mul(3).saturating_add(1);
    let avail = width
        .saturating_sub(border_overhead)
        .max(n.saturating_mul(2));
    let min_col = if avail >= n.saturating_mul(6) {
        6
    } else if avail >= n.saturating_mul(4) {
        4
    } else {
        2
    };
    let floor_col = min_col.min(4);

    let mut total: usize = 0;
    for &w in &nat_widths[..n] {
        total = total.saturating_add(w.max(floor_col));
    }

    if total > avail {
        let mut sum: usize = 0;
        for i in 0..n {
            let nat = nat_widths[i].max(floor_col);
            let scaled = match nat.checked_mul(avail) {
                Some(prod) => prod / total,
                None => ((nat as u128) * (avail as u128) / (total as u128)) as usize,
            };
            let w = scaled.max(min_col);
            out[i] = w;
            sum = sum.saturating_add(w);
        }
        if sum < avail {
            out[n - 1] = out[n - 1].saturating_add(avail - sum);
        } else if sum > avail {
            let mut excess = sum - avail;
            for cell_w in &mut out[..n] {
                if *cell_w > min_col && excess > 0 {
                    let take = (*cell_w - min_col).min(excess);
                    *cell_w -= take;
                    excess -= take;
                }
            }
        }
    } else {
        for i in 0..n {
            out[i] = nat_widths[i].max(floor_col);
        }
    }

    n
}

/// Render a Markdown table with rounded Unicode box borders and auto-wrapped columns.
#[must_use]
pub fn render_table(rows: &[Vec<String>], width: usize) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }
    let ncols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if ncols == 0 {
        return Vec::new();
    }

    let mut nat_widths = vec![4usize; ncols];
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            nat_widths[c] = nat_widths[c].max(styled_width(cell));
        }
    }

    let mut col_widths = vec![0usize; ncols];
    compute_table_col_widths_into(&nat_widths, width, &mut col_widths);

    let clamp_row = |line: String| -> String {
        if styled_width(&line) > width {
            fit_ansi(&line, width, "")
        } else {
            line
        }
    };

    let border = |l: &str, m: &str, r: &str| {
        let segs: Vec<String> = col_widths.iter().map(|&w| "─".repeat(w + 2)).collect();
        clamp_row(format!("{C_BORDER}{l}{}{r}{RST}", segs.join(m)))
    };

    let mut out = vec![border("╭", "┬", "╮")];
    for (ri, row) in rows.iter().enumerate() {
        let wrapped: Vec<Vec<String>> = (0..ncols)
            .map(|c| {
                let txt = row.get(c).map(String::as_str).unwrap_or("");
                wrap_ansi_line(txt, col_widths[c])
            })
            .collect();
        let max_h = wrapped.iter().map(Vec::len).max().unwrap_or(1);
        let row_bg = if ri == 0 {
            bg_rgb(46, 52, 64)
        } else if ri % 2 == 0 {
            bg_rgb(35, 39, 48)
        } else {
            String::new()
        };

        for li in 0..max_h {
            let mut line = format!("{C_BORDER}│{RST}");
            for c in 0..ncols {
                let raw_cell = wrapped[c].get(li).map(String::as_str).unwrap_or("");
                let cell_line = if ri == 0 {
                    format!("{BOLD}{C_CYAN}{raw_cell}{RST}{row_bg}")
                } else {
                    raw_cell.to_owned()
                };
                let fitted = fit_ansi(
                    &format!("{row_bg} {cell_line} "),
                    col_widths[c] + 2,
                    &row_bg,
                );
                line.push_str(&fitted);
                line.push_str(C_BORDER);
                line.push('│');
                line.push_str(RST);
            }
            out.push(clamp_row(line));
        }
        if ri == 0 {
            out.push(border("├", "┼", "┤"));
        }
    }
    out.push(border("╰", "┴", "╯"));
    out
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn kani_table_col_widths_fit_terminal_width() {
        let n: usize = kani::any();
        kani::assume((1..=4).contains(&n));
        let width: usize = kani::any();
        kani::assume(width <= 256);
        let n0: usize = kani::any();
        let n1: usize = kani::any();
        let n2: usize = kani::any();
        let n3: usize = kani::any();
        kani::assume(n0 <= 512 && n1 <= 512 && n2 <= 512 && n3 <= 512);
        let nat = [n0, n1, n2, n3];
        let mut out = [0usize; 4];
        let got = compute_table_col_widths_into(&nat[..n], width, &mut out);
        assert_eq!(got, n);
        let mut sum = 0usize;
        for i in 0..n {
            assert!(out[i] >= 2);
            sum = sum.saturating_add(out[i]);
        }
        let border_overhead = n * 3 + 1;
        if width > n * 5 {
            assert!(sum + border_overhead <= width);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn renders_headings_tables_code_tasklists_and_images() {
        let md = "\
# Title

- [x] Done task
- [ ] Open task

| Name | Status |
| --- | --- |
| DEV-10 | OK |

```rust
fn main() {}
```

![diagram](https://uploads.linear.app/a.png)
";
        let ignored = Config::default().ignored_prefixes();
        let res = render_markdown(
            md,
            MarkdownOpts {
                width: 72,
                linear_workspace: "acme",
                indent: "",
                ignored_prefixes: &ignored,
                show_images: true,
                cell: CellMetrics::default(),
                image_base_dir: None,
                max_diagram_rows: 36,
                mermaid_cache_dir: None,
            },
            |_| {
                ImageSlot::Ready(ImageDims {
                    width: 800,
                    height: 400,
                })
            },
        );
        let plain: String = res
            .lines
            .iter()
            .map(|l| strip_ansi(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("Title"));
        assert!(plain.contains("☑ Done task"));
        assert!(plain.contains("☐ Open task"));
        assert!(plain.contains("╭"));
        assert!(plain.contains("fn main() {}"));
        assert_eq!(res.placements.len(), 1);
        assert_eq!(
            res.referenced_images,
            vec!["https://uploads.linear.app/a.png"]
        );
    }

    #[test]
    fn mermaid_block_renders_kitty_slot_and_falls_back_on_failure_or_images_off() {
        let md = "```mermaid\nflowchart LR\n  A --> B\n```\n";
        let ignored = Config::default().ignored_prefixes();
        let base_opts = |show_images| MarkdownOpts {
            width: 72,
            linear_workspace: "acme",
            indent: "",
            ignored_prefixes: &ignored,
            show_images,
            cell: CellMetrics::default(),
            image_base_dir: None,
            max_diagram_rows: 36,
            mermaid_cache_dir: Some("/tmp/sukima-mermaid"),
        };

        // 1. Loading state shows the raw mermaid code block with a `(rendering…)` header
        //    and registers mermaid_blocks so the background renderer can replace it when ready.
        let loading = render_markdown(md, base_opts(true), |_| ImageSlot::Loading);
        assert_eq!(loading.mermaid_blocks.len(), 1);
        let (key, src) = &loading.mermaid_blocks[0];
        assert!(key.starts_with("mermaid://"));
        assert_eq!(src, "flowchart LR\n  A --> B");
        assert!(loading.placements.is_empty());
        let plain_loading: String = loading.lines.iter().map(|l| strip_ansi(l)).collect();
        assert!(plain_loading.contains("mermaid (rendering…)"));
        assert!(plain_loading.contains("flowchart LR"));

        // 2. Ready state emits a Kitty placement using the mermaid key.
        let ready = render_markdown(md, base_opts(true), |_| {
            ImageSlot::Ready(ImageDims {
                width: 600,
                height: 300,
            })
        });
        assert_eq!(ready.placements.len(), 1);
        assert_eq!(ready.placements[0].url, *key);
        let plain_ready: String = ready.lines.iter().map(|l| strip_ansi(l)).collect();
        assert!(plain_ready.contains("Mermaid diagram"));
        assert!(!plain_ready.contains("flowchart LR"));

        // 3. Failed state falls back to showing the raw fenced mermaid code block.
        let failed = render_markdown(md, base_opts(true), |_| ImageSlot::Failed);
        assert!(failed.placements.is_empty());
        let plain_failed: String = failed.lines.iter().map(|l| strip_ansi(l)).collect();
        assert!(plain_failed.contains("mermaid"));
        assert!(plain_failed.contains("flowchart LR"));

        // 4. Images OFF skips mermaid rendering and shows raw code block.
        let off = render_markdown(md, base_opts(false), |_| {
            ImageSlot::Ready(ImageDims {
                width: 600,
                height: 300,
            })
        });
        assert!(off.placements.is_empty());
        assert!(off.mermaid_blocks.is_empty());
        let plain_off: String = off.lines.iter().map(|l| strip_ansi(l)).collect();
        assert!(plain_off.contains("flowchart LR"));
    }
}
