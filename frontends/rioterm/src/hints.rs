use rio_backend::config::hints::Hint;
use rio_backend::crosswords::grid::Dimensions;
use rio_backend::crosswords::pos::{Column, Line, Pos};
use rio_backend::crosswords::square::Wide;
use rio_backend::event::EventListener;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// State for hint selection mode
pub struct HintState {
    /// Currently active hint configuration
    active_hint: Option<Rc<Hint>>,

    /// Visible matches for the current hint
    matches: Vec<HintMatch>,

    /// Labels for each match (as Vec<char>)
    labels: Vec<Vec<char>>,

    /// Keys pressed so far for hint selection
    keys: Vec<char>,

    /// Alphabet for generating labels
    alphabet: String,
}

/// A match found by a hint
#[derive(Debug, Clone)]
pub struct HintMatch {
    /// The text that was matched
    pub text: String,

    /// Start position of the match
    pub start: Pos,

    /// End position of the match
    pub end: Pos,

    /// The hint configuration that created this match
    pub hint: Rc<Hint>,
}

impl HintState {
    pub fn new(alphabet: String) -> Self {
        Self {
            active_hint: None,
            matches: Vec::new(),
            labels: Vec::new(),
            keys: Vec::new(),
            alphabet,
        }
    }

    /// Check if hint mode is active
    pub fn is_active(&self) -> bool {
        self.active_hint.is_some()
    }

    /// Start hint mode with the given hint configuration
    pub fn start(&mut self, hint: Rc<Hint>) {
        self.active_hint = Some(hint);
        self.keys.clear();
        // matches and labels will be updated by update_matches
    }

    /// Stop hint mode
    pub fn stop(&mut self) {
        self.active_hint = None;
        self.matches.clear();
        self.labels.clear();
        self.keys.clear();
    }

    /// Update visible matches for the current hint
    pub fn update_matches<T: EventListener>(
        &mut self,
        term: &rio_backend::crosswords::Crosswords<T>,
    ) {
        self.matches.clear();

        let hint = match &self.active_hint {
            Some(hint) => hint.clone(),
            None => {
                return;
            }
        };

        // Find regex matches if regex is specified
        if let Some(regex_pattern) = &hint.regex {
            if let Ok(regex) = onig::Regex::new(regex_pattern) {
                self.find_regex_matches(term, &regex, hint.clone());
            }
        }

        // Find OSC 8 hyperlinks if enabled
        if hint.hyperlinks {
            self.find_hyperlink_matches(term, hint.clone());
        }

        // Cancel hint mode if no matches found
        if self.matches.is_empty() {
            self.stop();
            return;
        }

        // Sort and dedup matches
        self.matches.sort_by_key(|m| (m.start.row, m.start.col));
        self.matches.dedup_by_key(|m| m.start);

        // Generate labels for matches
        self.generate_labels();
    }

    /// Handle keyboard input during hint selection
    pub fn keyboard_input<T: EventListener>(
        &mut self,
        term: &rio_backend::crosswords::Crosswords<T>,
        c: char,
    ) -> Option<HintMatch> {
        match c {
            // Use backspace to remove the last character pressed
            '\x08' | '\x1f' => {
                self.keys.pop();
                // Only update matches after backspace to regenerate visible labels
                self.update_matches(term);
                return None;
            }
            // Cancel hint highlighting on ESC/Ctrl+c
            '\x1b' | '\x03' => {
                self.stop();
                return None;
            }
            _ => (),
        }

        let hint = self.active_hint.as_ref()?;

        // Get visible labels (labels filtered by keys pressed so far)
        let visible_labels = self.visible_labels();

        // Find the last label starting with the input character
        let mut matching_labels = visible_labels.iter().rev();
        let (index, remaining_label) = matching_labels
            .find(|(_, remaining)| !remaining.is_empty() && remaining[0] == c)?;

        // Check if this completes the label (only one character remaining)
        if remaining_label.len() == 1 {
            let hint_match = self.matches.get(*index)?.clone();
            let hint_config = hint.clone();

            // Exit hint mode unless it requires explicit dismissal
            if hint_config.persist {
                self.keys.clear();
            } else {
                self.stop();
            }

            Some(hint_match)
        } else {
            // Store character to preserve the selection
            self.keys.push(c);
            None
        }
    }

    /// Get current matches
    pub fn matches(&self) -> &[HintMatch] {
        &self.matches
    }

    /// Get keys pressed so far
    #[allow(dead_code)]
    pub fn keys_pressed(&self) -> &[char] {
        &self.keys
    }

    /// Get visible labels (filtered by current input)
    pub fn visible_labels(&self) -> Vec<(usize, Vec<char>)> {
        let keys_len = self.keys.len();
        self.labels
            .iter()
            .enumerate()
            .filter_map(|(i, label)| {
                if label.len() >= keys_len && label[..keys_len] == self.keys[..] {
                    let remaining: Vec<char> = label[keys_len..].to_vec();
                    Some((i, remaining))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Update the alphabet used for hint labels
    #[allow(dead_code)]
    pub fn update_alphabet(&mut self, alphabet: &str) {
        if self.alphabet != alphabet {
            self.alphabet = alphabet.to_string();
            self.keys.clear();
        }
    }

    // Private helper methods

    fn find_regex_matches<T: EventListener>(
        &mut self,
        term: &rio_backend::crosswords::Crosswords<T>,
        regex: &onig::Regex,
        hint: Rc<Hint>,
    ) {
        let grid = &term.grid;
        let top = Line(-(grid.display_offset() as i32));
        let bottom = Line(top.0 + grid.screen_lines() as i32 - 1);

        // Scan logical lines, not rows: a link that wraps is one match
        // and keeps its whole span, even where that span reaches past
        // the viewport.
        let mut row = top;
        while row <= bottom {
            let line = LogicalLine::at(term, row);

            // Onig yields byte offsets into the text we handed it.
            for (start, end) in regex.find_iter(&line.text) {
                let Some(hint_match) = line.hint_match(start, end, hint.clone()) else {
                    continue;
                };

                // Only a match with a cell on screen can carry a label.
                if hint_match.end.row >= top && hint_match.start.row <= bottom {
                    self.matches.push(hint_match);
                }
            }

            row = Line(line.last_row.0 + 1);
        }
    }

    fn find_hyperlink_matches<T: EventListener>(
        &mut self,
        term: &rio_backend::crosswords::Crosswords<T>,
        hint: Rc<Hint>,
    ) {
        // Walk the visible region looking for OSC 8 hyperlink spans.
        //
        // Spans are found by comparing the hyperlink itself, not the
        // cell's `extras_id`: extras slots are interned by content, so
        // a cell that also carries combining marks holds a different
        // slot than its neighbors while belonging to the same link.
        // `Hyperlink` is an `Arc` around (id, uri); the comparison is
        // content equality, matching the OSC 8 `id=` semantics.
        let grid = &term.grid;
        let display_offset = grid.display_offset();
        let visible_lines = grid.screen_lines();

        for line_idx in 0..visible_lines {
            let line = Line(line_idx as i32 - display_offset as i32);
            if line < Line(0) || line.0 >= grid.total_lines() as i32 {
                continue;
            }

            let mut col = 0usize;
            let cols = grid.columns();
            while col < cols {
                let link = match term.cell_hyperlink(line, Column(col)) {
                    Some(link) => link,
                    None => {
                        col += 1;
                        continue;
                    }
                };

                // Found the start of a hyperlink span. Walk forward
                // while the cells carry the same hyperlink.
                let start_col = col;
                let mut end_col = col;
                while end_col < cols
                    && term.cell_hyperlink(line, Column(end_col)).as_ref() == Some(&link)
                {
                    end_col += 1;
                }

                // Look up the URI once for the whole span.
                if let Some(hyperlink) = term.cell_hyperlink(line, Column(start_col)) {
                    let mut uri = hyperlink.uri().to_string();
                    if hint.post_processing {
                        uri = post_process_hyperlink_uri(&uri);
                    }
                    self.matches.push(HintMatch {
                        text: uri,
                        start: Pos::new(line, Column(start_col)),
                        end: Pos::new(line, Column(end_col - 1)),
                        hint: hint.clone(),
                    });
                }

                col = end_col;
            }
        }
    }

    fn generate_labels(&mut self) {
        self.labels.clear();
        let mut generator = LabelGenerator::new(&self.alphabet);

        for _ in 0..self.matches.len() {
            self.labels.push(generator.next());
        }
    }
}

/// Maximum number of rows joined into one logical line.
///
/// A soft-wrapped line can in principle reach back through the whole
/// scrollback, so the join is bounded the same way the search bar bounds
/// its own scan (`screen::hint::MAX_SEARCH_LINES`).
const MAX_WRAPPED_ROWS: i32 = 100;

/// A row together with every row soft-wrapped onto it, plus the grid
/// position of each `char` of the text.
///
/// Hints have to be matched against the logical line rather than the
/// row. A URL that wraps is still one link, and matching row by row cuts
/// it at the row edge and turns its tail into a separate match. Keeping
/// a position per char is what maps a match in `text` back onto the
/// grid: byte offsets from the regex engine are not columns, and cells
/// holding double-width glyphs do not advance one column per char.
struct LogicalLine {
    text: String,
    positions: Vec<Pos>,

    /// Last row the line covers, blank tail included. Scans step by
    /// logical line, so they need it even when the tail holds no text.
    last_row: Line,
}

impl LogicalLine {
    /// Build the logical line that `row` belongs to.
    fn at<T: EventListener>(
        term: &rio_backend::crosswords::Crosswords<T>,
        row: Line,
    ) -> Self {
        let grid = &term.grid;
        let anchor = Pos::new(row, Column(0));
        let first = term
            .line_search_left(anchor)
            .row
            .max(Line(row.0.saturating_sub(MAX_WRAPPED_ROWS)));
        let last = term
            .line_search_right(anchor)
            .row
            .min(Line(row.0.saturating_add(MAX_WRAPPED_ROWS)));

        let mut text = String::new();
        let mut positions = Vec::new();

        for row in first.0..=last.0 {
            let line = Line(row);
            for col in 0..grid.columns() {
                let square = grid[line][Column(col)];

                // The second cell of a double-width glyph carries no
                // char of its own.
                if matches!(square.wide(), Wide::Spacer | Wide::LeadingSpacer) {
                    continue;
                }

                // Cells nothing was ever printed to hold NUL, which the
                // hint regexes expect to see as blanks.
                let c = match square.c() {
                    '\0' => ' ',
                    c => c,
                };

                text.push(c);
                positions.push(Pos::new(line, Column(col)));
            }
        }

        // Only the last row can carry trailing blanks: a row that wraps
        // is full by definition.
        text.truncate(text.trim_end().len());
        positions.truncate(text.chars().count());

        Self {
            text,
            positions,
            last_row: last,
        }
    }

    /// Index into `text` of the char shown at `point`, when the point is
    /// part of this logical line.
    fn char_at(&self, point: Pos) -> Option<usize> {
        self.positions.iter().position(|pos| *pos == point)
    }

    /// Build the match for the byte range `start..end` of `text`.
    ///
    /// Post-processing only ever drops chars off the end, so the start
    /// position carries over and the end position is looked up again
    /// from whatever length survived.
    fn hint_match(&self, start: usize, end: usize, hint: Rc<Hint>) -> Option<HintMatch> {
        let first = self.text[..start].chars().count();
        let mut text = self.text[start..end].to_string();

        if hint.post_processing {
            text = post_process_hyperlink_uri(&text);
        }

        let len = text.chars().count();
        if len == 0 {
            return None;
        }

        Some(HintMatch {
            text,
            start: *self.positions.get(first)?,
            end: *self.positions.get(first + len - 1)?,
            hint,
        })
    }
}

/// Find the hint match covering `point`, following soft wraps.
pub fn regex_match_at<T: EventListener>(
    term: &rio_backend::crosswords::Crosswords<T>,
    point: Pos,
    regex: &onig::Regex,
    hint: Rc<Hint>,
) -> Option<HintMatch> {
    let grid = &term.grid;
    if point.row >= grid.total_lines() as i32 || point.col.0 >= grid.columns() {
        return None;
    }

    // A point on the second cell of a double-width glyph belongs to the
    // glyph itself.
    let point = if grid[point.row][point.col].wide() == Wide::Spacer {
        Pos::new(point.row, point.col - 1)
    } else {
        point
    };

    let line = LogicalLine::at(term, point.row);
    let index = line.char_at(point)?;

    // Onig yields byte offsets into the text we handed it.
    for (start, end) in regex.find_iter(&line.text) {
        let first = line.text[..start].chars().count();
        let last = first + line.text[start..end].chars().count();

        if index < first || index >= last {
            continue;
        }

        return line.hint_match(start, end, hint);
    }

    None
}

/// Generates hint labels using the specified alphabet
struct LabelGenerator {
    alphabet: Vec<char>,
    indices: Vec<usize>,
}

impl LabelGenerator {
    fn new(alphabet: &str) -> Self {
        Self {
            alphabet: alphabet.chars().collect(),
            indices: vec![0],
        }
    }

    fn next(&mut self) -> Vec<char> {
        let label = self.current_label();
        self.increment();
        label
    }

    fn current_label(&self) -> Vec<char> {
        self.indices
            .iter()
            .rev()
            .map(|&i| self.alphabet[i])
            .collect()
    }

    fn increment(&mut self) {
        let mut carry = true;
        let mut pos = 0;

        while carry && pos < self.indices.len() {
            self.indices[pos] += 1;
            if self.indices[pos] >= self.alphabet.len() {
                self.indices[pos] = 0;
                pos += 1;
            } else {
                carry = false;
            }
        }

        if carry {
            self.indices.push(0);
        }
    }
}

/// URI scheme prefixes that should never be resolved as file paths.
/// Matches the scheme branch of `DEFAULT_URL_REGEX`.
const URI_SCHEMES: &[&str] = &[
    "ipfs:",
    "ipns:",
    "magnet:",
    "mailto:",
    "gemini://",
    "gopher://",
    "https://",
    "http://",
    "news:",
    "file:",
    "git://",
    "ssh:",
    "ssh://",
    "ftp://",
    "tel:",
];

/// If `text` looks like a local filesystem path, resolve it against `cwd` and
/// return the absolute path when it exists on disk. Returns `None` for
/// URL-scheme strings, paths that don't exist, or anything we can't resolve
/// (e.g. relative path with no known `cwd`). On `None`, the caller should
/// fall back to the raw text and let the OS opener handle it.
///
/// Modelled on ghostty's `resolvePathForOpening` (`src/Surface.zig:2045`).
/// core only joins relative paths against the OSC 7 cwd; tilde
/// expansion lives in the macOS apprt's Swift `openURL`
/// (`.App.swift:715`, via `NSString.standardizingPath`), so `~/x`
/// works on macOS but isn't expanded on Linux/BSD where `xdg-open` gets the
/// literal `~`. Rio doesn't have a per-platform apprt layer, so we do the
/// expansion here to get consistent cross-platform behaviour:
///
/// 1. `~/x` and `~` expand via `dirs::home_dir()`.
/// 2. `$VAR/x` expands via `std::env::var` (ghostty doesn't do this on any
///    platform).
/// 3. Strings starting with a known URI scheme are rejected up front so the
///    OS opener routes them as URLs (saves one filesystem syscall vs
///    ghostty's "join cwd + stat → fail" path).
/// 4. Absolute paths are existence-checked too. short-circuits
///    absolute paths to `None` (caller passes raw); user-visible behaviour
///    is the same since the raw and resolved strings match.
pub fn resolve_path_for_opening(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }

    // Scheme URLs are not paths — let the OS opener route them.
    if URI_SCHEMES.iter().any(|s| text.starts_with(s)) {
        return None;
    }

    // Expand a recognized path prefix. Anything falling through is treated as
    // a bare relative path (e.g. `src/main.rs`).
    let expanded: PathBuf = if let Some(rest) = text.strip_prefix("~/") {
        dirs::home_dir()?.join(rest)
    } else if text == "~" {
        dirs::home_dir()?
    } else if let Some(rest) = text.strip_prefix('$') {
        let (var_name, tail) = rest.split_once('/').unwrap_or((rest, ""));
        if var_name.is_empty() {
            return None;
        }
        let value = std::env::var(var_name).ok()?;
        let base = PathBuf::from(value);
        if tail.is_empty() {
            base
        } else {
            base.join(tail)
        }
    } else {
        PathBuf::from(text)
    };

    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        cwd?.join(expanded)
    };

    if absolute.exists() {
        Some(absolute)
    } else {
        None
    }
}

/// Trim a matched URI down to what a link should actually open: drop
/// trailing delimiters, and cut at a closing bracket that was never
/// opened, so surrounding prose stays out of the target.
pub fn post_process_hyperlink_uri(uri: &str) -> String {
    let chars: Vec<char> = uri.chars().collect();
    if chars.is_empty() {
        return String::new();
    }

    let mut end_idx = chars.len() - 1;
    let mut open_parents = 0;
    let mut open_brackets = 0;

    // First pass: handle uneven brackets/parentheses
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '(' => open_parents += 1,
            '[' => open_brackets += 1,
            ')' => {
                if open_parents == 0 {
                    // Unmatched closing parenthesis, truncate here
                    end_idx = i.saturating_sub(1);
                    break;
                } else {
                    open_parents -= 1;
                }
            }
            ']' => {
                if open_brackets == 0 {
                    // Unmatched closing bracket, truncate here
                    end_idx = i.saturating_sub(1);
                    break;
                } else {
                    open_brackets -= 1;
                }
            }
            _ => (),
        }
    }

    // Second pass: remove trailing delimiters
    while end_idx > 0 {
        match chars[end_idx] {
            '.' | ',' | ':' | ';' | '?' | '!' | '(' | '[' | '\'' => {
                end_idx = end_idx.saturating_sub(1);
            }
            _ => break,
        }
    }

    chars.into_iter().take(end_idx + 1).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rio_backend::ansi::CursorShape;
    use rio_backend::config::hints::{HintAction, HintInternalAction, DEFAULT_URL_REGEX};
    use rio_backend::crosswords::grid::Scroll;
    use rio_backend::crosswords::{Crosswords, CrosswordsSize};
    use rio_backend::event::{VoidListener, WindowId};
    use rio_backend::performer::handler::Processor;

    fn term_with(cols: usize, rows: usize, input: &str) -> Crosswords<VoidListener> {
        let mut term = Crosswords::new(
            CrosswordsSize::new(cols, rows),
            CursorShape::Block,
            VoidListener,
            WindowId::from(0),
            0,
            100,
        );
        let mut parser = Processor::default();
        parser.advance(&mut term, input.as_bytes());
        term
    }

    fn url_hint() -> Rc<Hint> {
        Rc::new(Hint {
            regex: Some(DEFAULT_URL_REGEX.to_string()),
            hyperlinks: false,
            post_processing: true,
            persist: false,
            action: HintAction::Action {
                action: HintInternalAction::Open,
            },
            mouse: Default::default(),
            binding: None,
        })
    }

    fn url_regex() -> onig::Regex {
        onig::Regex::new(DEFAULT_URL_REGEX).unwrap()
    }

    #[test]
    fn regex_match_at_joins_wrapped_rows() {
        let url = "https://kagi.com/aaa/bbb/index.html";
        let term = term_with(20, 5, url);

        let from_first_row = regex_match_at(
            &term,
            Pos::new(Line(0), Column(3)),
            &url_regex(),
            url_hint(),
        )
        .expect("no match on the first row of the link");

        assert_eq!(from_first_row.text, url);
        assert_eq!(from_first_row.start, Pos::new(Line(0), Column(0)));
        assert_eq!(from_first_row.end, Pos::new(Line(1), Column(14)));

        let from_second_row = regex_match_at(
            &term,
            Pos::new(Line(1), Column(2)),
            &url_regex(),
            url_hint(),
        )
        .expect("no match on the wrapped row of the link");

        assert_eq!(from_second_row.text, url);
        assert_eq!(from_second_row.start, from_first_row.start);
        assert_eq!(from_second_row.end, from_first_row.end);
    }

    #[test]
    fn regex_match_at_keeps_unwrapped_matches() {
        let term = term_with(40, 5, "see https://kagi.com/ok now");

        let hint_match = regex_match_at(
            &term,
            Pos::new(Line(0), Column(6)),
            &url_regex(),
            url_hint(),
        )
        .expect("no match on an unwrapped link");

        assert_eq!(hint_match.text, "https://kagi.com/ok");
        assert_eq!(hint_match.start, Pos::new(Line(0), Column(4)));
        assert_eq!(hint_match.end, Pos::new(Line(0), Column(22)));
    }

    #[test]
    fn regex_match_at_ignores_cells_outside_a_match() {
        let term = term_with(40, 5, "see https://kagi.com/ok now");

        assert!(regex_match_at(
            &term,
            Pos::new(Line(0), Column(1)),
            &url_regex(),
            url_hint()
        )
        .is_none());
        assert!(regex_match_at(
            &term,
            Pos::new(Line(0), Column(30)),
            &url_regex(),
            url_hint()
        )
        .is_none());
    }

    #[test]
    fn regex_match_at_accounts_for_double_width_glyphs() {
        let term = term_with(40, 5, "日本 https://kagi.com/ok");

        let hint_match = regex_match_at(
            &term,
            Pos::new(Line(0), Column(8)),
            &url_regex(),
            url_hint(),
        )
        .expect("no match after a double-width glyph");

        assert_eq!(hint_match.text, "https://kagi.com/ok");
        assert_eq!(hint_match.start, Pos::new(Line(0), Column(5)));
        assert_eq!(hint_match.end, Pos::new(Line(0), Column(23)));
    }

    #[test]
    fn regex_match_at_stops_at_a_hard_line_break() {
        let term = term_with(20, 5, "https://kagi.com/aa\r\nbb/index.html");

        let hint_match = regex_match_at(
            &term,
            Pos::new(Line(0), Column(3)),
            &url_regex(),
            url_hint(),
        )
        .expect("no match on the first row");

        assert_eq!(hint_match.text, "https://kagi.com/aa");
        assert_eq!(hint_match.start, Pos::new(Line(0), Column(0)));
        assert_eq!(hint_match.end, Pos::new(Line(0), Column(18)));
    }

    #[test]
    fn regex_match_at_drops_trailing_delimiters_across_a_wrap() {
        let url = "https://kagi.com/aaa/bbb/index.html";
        let term = term_with(20, 5, &format!("{url}."));

        let hint_match = regex_match_at(
            &term,
            Pos::new(Line(1), Column(2)),
            &url_regex(),
            url_hint(),
        )
        .expect("no match on the wrapped row of the link");

        assert_eq!(hint_match.text, url);
        assert_eq!(hint_match.end, Pos::new(Line(1), Column(14)));
    }

    #[test]
    fn hint_mode_matches_a_wrapped_link_once() {
        let url = "https://kagi.com/aaa/bbb/index.html";
        let term = term_with(20, 5, url);

        let mut state = HintState::new("ab".to_string());
        state.start(url_hint());
        state.update_matches(&term);

        assert_eq!(state.matches().len(), 1);
        assert_eq!(state.matches()[0].text, url);
        assert_eq!(state.matches()[0].start, Pos::new(Line(0), Column(0)));
        assert_eq!(state.matches()[0].end, Pos::new(Line(1), Column(14)));
        assert_eq!(state.visible_labels().len(), 1);
    }

    #[test]
    fn hint_mode_keeps_every_link_of_one_logical_line() {
        let term = term_with(20, 5, "https://a.co/one and https://b.co/two");

        let mut state = HintState::new("ab".to_string());
        state.start(url_hint());
        state.update_matches(&term);

        let texts: Vec<&str> = state.matches().iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, vec!["https://a.co/one", "https://b.co/two"]);
    }

    #[test]
    fn hint_mode_skips_links_scrolled_into_history() {
        let term = term_with(20, 2, "https://a.co/one\r\n\r\nhttps://b.co/two");

        let mut state = HintState::new("ab".to_string());
        state.start(url_hint());
        state.update_matches(&term);

        let texts: Vec<&str> = state.matches().iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, vec!["https://b.co/two"]);
    }

    #[test]
    fn hint_mode_matches_the_scrolled_back_viewport() {
        let mut term = term_with(20, 2, "https://a.co/one\r\n\r\nhttps://b.co/two");
        term.scroll_display(Scroll::Delta(2));

        let mut state = HintState::new("ab".to_string());
        state.start(url_hint());
        state.update_matches(&term);

        let texts: Vec<&str> = state.matches().iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, vec!["https://a.co/one"]);
    }

    #[test]
    fn test_post_process_hyperlink_uri() {
        // Test removing trailing parenthesis
        assert_eq!(
            post_process_hyperlink_uri("https://example.com)"),
            "https://example.com"
        );

        // Test removing trailing comma
        assert_eq!(
            post_process_hyperlink_uri("https://example.com,"),
            "https://example.com"
        );

        // Test removing trailing period
        assert_eq!(
            post_process_hyperlink_uri("https://example.com."),
            "https://example.com"
        );

        // Test handling balanced parentheses (should keep them)
        assert_eq!(
            post_process_hyperlink_uri("https://example.com/path(with)parens"),
            "https://example.com/path(with)parens"
        );

        // Test handling unbalanced parentheses
        assert_eq!(
            post_process_hyperlink_uri("https://example.com/path)"),
            "https://example.com/path"
        );

        // Test handling multiple trailing delimiters
        assert_eq!(
            post_process_hyperlink_uri("https://example.com.'),"),
            "https://example.com"
        );

        // Test markdown-style URLs
        assert_eq!(
            post_process_hyperlink_uri("https://example.com)"),
            "https://example.com"
        );

        // Test handling unbalanced brackets
        assert_eq!(
            post_process_hyperlink_uri("https://example.com/path]"),
            "https://example.com/path"
        );

        // Test balanced brackets (should keep them)
        assert_eq!(
            post_process_hyperlink_uri("https://example.com/path[with]brackets"),
            "https://example.com/path[with]brackets"
        );
    }

    #[test]
    fn test_label_generator() {
        let mut gen = LabelGenerator::new("abc");
        assert_eq!(gen.next(), vec!['a']);
        assert_eq!(gen.next(), vec!['b']);
        assert_eq!(gen.next(), vec!['c']);
        assert_eq!(gen.next(), vec!['a', 'a']);
        assert_eq!(gen.next(), vec!['a', 'b']);
        assert_eq!(gen.next(), vec!['a', 'c']);
        assert_eq!(gen.next(), vec!['b', 'a']);
    }

    #[test]
    fn test_hint_state_lifecycle() {
        let mut state = HintState::new("abc".to_string());
        assert!(!state.is_active());

        let hint = Rc::new(Hint {
            regex: Some("test".to_string()),
            hyperlinks: false,
            post_processing: true,
            persist: false,
            action: HintAction::Action {
                action: HintInternalAction::Copy,
            },
            mouse: Default::default(),
            binding: None,
        });

        state.start(hint);
        assert!(state.is_active());

        state.stop();
        assert!(!state.is_active());
    }

    #[test]
    fn test_visible_labels() {
        let mut state = HintState::new("abc".to_string());
        state.labels = vec![vec!['a'], vec!['b'], vec!['a', 'b'], vec!['a', 'c']];

        // No input - all labels visible
        let visible = state.visible_labels();
        assert_eq!(visible.len(), 4);

        // Input "a" - should show labels that start with "a"
        state.keys = vec!['a'];
        let visible = state.visible_labels();
        assert_eq!(visible.len(), 3); // "a", "ab", "ac"
        assert_eq!(visible[0].1, Vec::<char>::new()); // "a" with "a" removed = []
        assert_eq!(visible[1].1, vec!['b']); // "ab" with "a" removed = ['b']
        assert_eq!(visible[2].1, vec!['c']); // "ac" with "a" removed = ['c']
    }

    #[test]
    fn test_keyboard_input_logic() {
        let mut state = HintState::new("jfkdls".to_string());

        // Simulate having some labels
        state.labels = vec![
            vec!['j'], // index 0
            vec!['f'], // index 1
            vec!['k'], // index 2
            vec!['d'], // index 3
            vec!['l'], // index 4
            vec!['s'], // index 5
        ];

        // Simulate having matches (we'll use dummy matches)
        state.matches = vec![
            HintMatch {
                text: "match0".to_string(),
                start: rio_backend::crosswords::pos::Pos::new(
                    rio_backend::crosswords::pos::Line(0),
                    rio_backend::crosswords::pos::Column(0),
                ),
                end: rio_backend::crosswords::pos::Pos::new(
                    rio_backend::crosswords::pos::Line(0),
                    rio_backend::crosswords::pos::Column(5),
                ),
                hint: Rc::new(Hint {
                    regex: Some("test".to_string()),
                    hyperlinks: false,
                    post_processing: true,
                    persist: false,
                    action: HintAction::Action {
                        action: HintInternalAction::Copy,
                    },
                    mouse: Default::default(),
                    binding: None,
                }),
            },
            HintMatch {
                text: "match1".to_string(),
                start: rio_backend::crosswords::pos::Pos::new(
                    rio_backend::crosswords::pos::Line(0),
                    rio_backend::crosswords::pos::Column(10),
                ),
                end: rio_backend::crosswords::pos::Pos::new(
                    rio_backend::crosswords::pos::Line(0),
                    rio_backend::crosswords::pos::Column(15),
                ),
                hint: Rc::new(Hint {
                    regex: Some("test".to_string()),
                    hyperlinks: false,
                    post_processing: true,
                    persist: false,
                    action: HintAction::Action {
                        action: HintInternalAction::Copy,
                    },
                    mouse: Default::default(),
                    binding: None,
                }),
            },
        ];

        let hint = Rc::new(Hint {
            regex: Some("test".to_string()),
            hyperlinks: false,
            post_processing: true,
            persist: false,
            action: HintAction::Action {
                action: HintInternalAction::Copy,
            },
            mouse: Default::default(),
            binding: None,
        });

        state.active_hint = Some(hint);

        // Test keyboard input logic without needing a terminal
        // Test that 'j' should match the first label
        let mut test_keys = state.keys.clone();
        test_keys.push('j');

        let mut matching_indices = Vec::new();
        for (i, label) in state.labels.iter().enumerate() {
            if label.len() >= test_keys.len() && label[..test_keys.len()] == test_keys[..]
            {
                matching_indices.push(i);
            }
        }

        assert!(
            !matching_indices.is_empty(),
            "Should find matching labels for 'j'"
        );
        assert_eq!(matching_indices, vec![0], "Should match index 0 for 'j'");

        // Test that the label should be completed (single character)
        let index = *matching_indices.last().unwrap();
        let label = &state.labels[index];
        assert_eq!(
            label.len(),
            test_keys.len(),
            "Label should be completed with single character"
        );
    }

    #[test]
    fn test_resolve_path_skips_scheme_urls() {
        assert!(resolve_path_for_opening("https://example.com", None).is_none());
        assert!(resolve_path_for_opening("mailto:a@b.c", None).is_none());
        assert!(resolve_path_for_opening("file:///tmp", None).is_none());
        assert!(resolve_path_for_opening("ssh://host/path", None).is_none());
    }

    #[test]
    fn test_resolve_path_returns_none_when_nonexistent() {
        let cwd = std::env::temp_dir();
        assert!(resolve_path_for_opening(
            "rio-definitely-does-not-exist-xyz",
            Some(&cwd)
        )
        .is_none());
        assert!(resolve_path_for_opening(
            "./rio-definitely-does-not-exist-xyz",
            Some(&cwd)
        )
        .is_none());
    }

    #[test]
    fn test_resolve_path_absolute_existing_file() {
        let tmp = std::env::temp_dir();
        let file = tmp.join("rio-test-resolve-abs.txt");
        std::fs::write(&file, "hi").unwrap();

        let resolved = resolve_path_for_opening(&file.to_string_lossy(), None).unwrap();
        // PathBuf::exists() follows symlinks; on macOS /tmp is a symlink to
        // /private/tmp, so compare existence rather than exact paths.
        assert!(resolved.exists());

        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn test_resolve_path_relative_joined_with_cwd() {
        let tmp = std::env::temp_dir();
        let subdir = tmp.join("rio-test-resolve-dir");
        std::fs::create_dir_all(&subdir).unwrap();
        let file = subdir.join("child.txt");
        std::fs::write(&file, "hi").unwrap();

        let resolved = resolve_path_for_opening("child.txt", Some(&subdir)).unwrap();
        assert!(resolved.exists());
        assert!(resolved.ends_with("child.txt"));

        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&subdir);
    }

    #[test]
    fn test_resolve_path_dot_relative_joined_with_cwd() {
        let tmp = std::env::temp_dir();
        let subdir = tmp.join("rio-test-resolve-dot-dir");
        std::fs::create_dir_all(&subdir).unwrap();
        let file = subdir.join("dot-child.txt");
        std::fs::write(&file, "hi").unwrap();

        let resolved =
            resolve_path_for_opening("./dot-child.txt", Some(&subdir)).unwrap();
        assert!(resolved.exists());

        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&subdir);
    }

    #[test]
    fn test_resolve_path_requires_cwd_for_relative() {
        // With no cwd and a relative path, we can't resolve; return None.
        assert!(resolve_path_for_opening("foo/bar.txt", None).is_none());
    }

    #[test]
    fn test_resolve_path_expands_env_var() {
        let tmp = std::env::temp_dir();
        // Safety: setting an env var inside a process-local test. This is
        // unsafe in Rust 2024; rio-backend uses an earlier edition so it's
        // permitted here. If rio moves to 2024 this test needs adjustment.
        unsafe {
            std::env::set_var("RIO_TEST_PATH_VAR", tmp.to_string_lossy().to_string());
        }

        let file = tmp.join("rio-test-env-var.txt");
        std::fs::write(&file, "hi").unwrap();

        let resolved =
            resolve_path_for_opening("$RIO_TEST_PATH_VAR/rio-test-env-var.txt", None)
                .unwrap();
        assert!(resolved.exists());

        let _ = std::fs::remove_file(&file);
        unsafe {
            std::env::remove_var("RIO_TEST_PATH_VAR");
        }
    }
}
