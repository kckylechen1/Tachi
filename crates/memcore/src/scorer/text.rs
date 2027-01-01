use std::collections::HashSet;

use crate::noise::is_cjk;
use crate::recall_config::RecallConfig;
use crate::types::MemoryEntry;

/// Simple tokeniser for symbolic (bag-of-words) scoring.
/// - Latin/ASCII: splits on non-alphanumeric, filters tokens < 2 chars.
/// - CJK (Chinese/Japanese/Korean): emits each character as an individual token.
pub fn tokenize(s: &str) -> Vec<String> {
    let lower = s.to_lowercase();
    let mut tokens = Vec::new();
    let mut current = String::new();

    for ch in lower.chars() {
        if is_cjk(ch) {
            // Flush any pending ASCII token
            if current.len() >= 2 {
                tokens.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            // Emit each CJK character as its own token
            tokens.push(ch.to_string());
        } else if ch.is_alphanumeric() {
            current.push(ch);
        } else {
            // Separator: flush pending ASCII token
            if current.len() >= 2 {
                tokens.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
        }
    }
    // Flush trailing
    if current.len() >= 2 {
        tokens.push(current);
    }
    tokens
}

/// Calls `on_token` with every token [`tokenize`] would emit for `s`, in the
/// same order, as a borrowed slice of the lowercased text instead of an owned
/// `String`. Stops early (and returns `false`) when `on_token` returns
/// `false`.
///
/// The token rules are exactly [`tokenize`]'s: the whole string is lowercased
/// with `str::to_lowercase` first (so context-sensitive mappings such as the
/// Greek final sigma match), a CJK character is its own token, an
/// alphanumeric run is one token when it is at least 2 **bytes** long, and
/// everything else separates. A string that `str::to_lowercase` would leave
/// unchanged is borrowed as-is.
pub(crate) fn for_each_token(s: &str, mut on_token: impl FnMut(&str) -> bool) -> bool {
    let lower: std::borrow::Cow<'_, str> = if s.is_ascii() {
        if s.bytes().any(|byte| byte.is_ascii_uppercase()) {
            std::borrow::Cow::Owned(s.to_ascii_lowercase())
        } else {
            std::borrow::Cow::Borrowed(s)
        }
    } else if s.chars().any(changes_when_lowercased) {
        std::borrow::Cow::Owned(s.to_lowercase())
    } else {
        std::borrow::Cow::Borrowed(s)
    };
    let lower = lower.as_ref();
    // Byte offset where the pending alphanumeric run starts, if any.
    let mut run_start: Option<usize> = None;
    for (offset, ch) in lower.char_indices() {
        if is_cjk(ch) {
            if let Some(start) = run_start.take() {
                if offset - start >= 2 && !on_token(&lower[start..offset]) {
                    return false;
                }
            }
            if !on_token(&lower[offset..offset + ch.len_utf8()]) {
                return false;
            }
        } else if ch.is_alphanumeric() {
            run_start.get_or_insert(offset);
        } else if let Some(start) = run_start.take() {
            if offset - start >= 2 && !on_token(&lower[start..offset]) {
                return false;
            }
        }
    }
    if let Some(start) = run_start {
        if lower.len() - start >= 2 && !on_token(&lower[start..]) {
            return false;
        }
    }
    true
}

/// Whether `str::to_lowercase` rewrites `ch`. More than the `Uppercase`
/// property: titlecase letters and a few others are rewritten too.
#[inline]
fn changes_when_lowercased(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_uppercase();
    }
    // CJK ideographs are not cased (`cjk_characters_are_uncased` holds the
    // ranges to it), so the range test spares them the mapping lookup.
    if is_cjk(ch) {
        return false;
    }
    let mut lower = ch.to_lowercase();
    lower.next() != Some(ch) || lower.next().is_some()
}

/// Long CJK queries need coverage beyond incidental pairs. Short queries
/// retain partial-token recall; mixed technical tokens can stand alone.
pub(crate) struct CjkLexicalEvidence {
    pairs: HashSet<String>,
    phrases: Vec<(usize, String)>,
    other: SymbolicQuery,
    aliases: Vec<SymbolicQuery>,
    requires_non_cjk_subject: bool,
}

impl CjkLexicalEvidence {
    pub(crate) fn new<I: Iterator<Item = &'static [&'static str]>>(
        query: &str,
        expanded: &SymbolicQuery,
        aliases_for: impl Fn(&str) -> I,
    ) -> Self {
        let chars: Vec<char> = query.chars().collect();
        let pairs: HashSet<String> = chars
            .windows(2)
            .filter(|pair| pair[0] != pair[1] && is_cjk(pair[0]) && is_cjk(pair[1]))
            .map(|pair| pair.iter().collect())
            .collect();
        let phrases: Vec<(usize, String)> = chars
            .windows(3)
            .enumerate()
            .filter(|(_, span)| {
                span.iter().all(|c| is_cjk(*c)) && span.iter().any(|c| *c != span[0])
            })
            .map(|(pos, span)| (pos, span.iter().collect()))
            .collect();
        // Keep literal terms and single-token synonyms independent. A
        // truncated multiword alias must not leave a standalone fragment.
        let mut aliases = Vec::new();
        let mut fragments = HashSet::new();
        if !pairs.is_empty() {
            let literal = SymbolicQuery::new(query);
            let mut independent = HashSet::new();
            for token in &literal.tokens {
                for parts in aliases_for(token) {
                    if let [word] = parts {
                        independent.insert(*word);
                        continue;
                    }
                    fragments.extend(parts.iter().copied());
                    // The expansion budget can end mid-group. Check the full
                    // alias for evidence without adding any scoring terms.
                    if parts.iter().any(|part| expanded.position(part).is_some()) {
                        aliases.push(SymbolicQuery::new(&parts.join(" ")));
                    }
                }
            }
            fragments
                .retain(|word| literal.position(word).is_none() && !independent.contains(word));
        }
        let other = expanded
            .tokens
            .iter()
            .map(String::as_str)
            .filter(|token| !token.chars().any(is_cjk) && !fragments.contains(token))
            .collect::<Vec<_>>()
            .join(" ");
        let requires_non_cjk_subject = !pairs.is_empty()
            && query
                .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
                .any(|span| {
                    !span.contains(['_', '-'])
                        && span.bytes().all(|b| b.is_ascii_alphabetic())
                        && span.as_bytes().windows(2).any(|pair| {
                            pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase()
                        })
                });
        Self {
            pairs,
            phrases,
            other: SymbolicQuery::new(&other),
            aliases,
            requires_non_cjk_subject,
        }
    }

    pub(crate) fn matches_non_cjk(&self, entry: &MemoryEntry) -> bool {
        self.other.score_entry(entry) > 0.0
            || self
                .aliases
                .iter()
                .any(|alias| alias.score_entry(entry) == 1.0)
    }

    pub(crate) fn is_pure_cjk(&self) -> bool {
        !self.pairs.is_empty()
            && self.other.distinct_token_count() == 0
            && !self.requires_non_cjk_subject
    }

    pub(crate) fn missed_substantive_non_cjk_subject(&self, entry: &MemoryEntry) -> bool {
        self.pairs.len() > 5
            && self
                .other
                .tokens
                .iter()
                .any(|token| is_substantive_non_cjk_subject_token(token))
            && !self.matches(entry)
    }

    pub(crate) fn has_corroborated_cjk_pair(&self, entry: &MemoryEntry) -> bool {
        if !self.is_pure_cjk() {
            return false;
        }
        let mut fields = [
            entry.id.as_str(),
            entry.path.as_str(),
            entry.topic.as_str(),
            entry.summary.as_str(),
            entry.text.as_str(),
        ]
        .into_iter()
        .chain(entry.keywords.iter().map(String::as_str))
        .chain(entry.entities.iter().map(String::as_str));
        fields.any(|field| self.pairs.iter().any(|pair| field.contains(pair.as_str())))
    }

    pub(crate) fn matches(&self, entry: &MemoryEntry) -> bool {
        if self.pairs.is_empty() || self.matches_non_cjk(entry) {
            return true;
        }
        if self.requires_non_cjk_subject {
            return false;
        }
        let fields: Vec<&str> = [
            entry.id.as_str(),
            entry.path.as_str(),
            entry.topic.as_str(),
            entry.summary.as_str(),
            entry.text.as_str(),
        ]
        .into_iter()
        .chain(entry.keywords.iter().map(String::as_str))
        .chain(entry.entities.iter().map(String::as_str))
        .collect();
        // When a long mixed query also carried non-CJK terms that this entry
        // missed completely, one 3-Han question boilerplate span ("为什么",
        // "的记录") or scattered two-character pairs are not enough to bypass
        // the subject miss.
        let missed_non_cjk_in_long_query =
            self.pairs.len() > 5 && self.other.distinct_token_count() > 0;
        let required_phrases = if missed_non_cjk_in_long_query { 2 } else { 1 };
        let mut matched_phrases = HashSet::new();
        let mut next_phrase_pos = 0usize;
        for (pos, phrase) in &self.phrases {
            if *pos < next_phrase_pos || matched_phrases.contains(phrase.as_str()) {
                continue;
            }
            if fields.iter().any(|field| field.contains(phrase.as_str())) {
                matched_phrases.insert(phrase.as_str());
                if matched_phrases.len() >= required_phrases {
                    return true;
                }
                next_phrase_pos = pos + 3;
            }
        }
        if missed_non_cjk_in_long_query {
            return false;
        }
        // Preserve short-query partial recall (up to six contiguous Han chars).
        let required = if self.pairs.len() <= 5 {
            1
        } else {
            self.pairs.len().div_ceil(3)
        };
        self.pairs
            .iter()
            .filter(|pair| fields.iter().any(|field| field.contains(pair.as_str())))
            .take(required)
            .count()
            >= required
    }
}

fn is_substantive_non_cjk_subject_token(token: &str) -> bool {
    if token.chars().count() < 4 {
        return false;
    }
    !matches!(
        token,
        "also"
            | "been"
            | "does"
            | "from"
            | "have"
            | "into"
            | "more"
            | "only"
            | "over"
            | "some"
            | "than"
            | "that"
            | "then"
            | "this"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "with"
    )
}

/// Literal object evidence for queries with explicit engineering identifiers.
/// Ordinary words, acronyms and two-part proper names are deliberately left to
/// the existing lexical/vector evidence rules. This is not semantic abstention.
pub(crate) struct IdentifierEvidence {
    identifiers: Vec<IdentifierConstraint>,
    versions: HashSet<String>,
}

struct IdentifierConstraint {
    text: String,
    swap_hyphen_underscore: bool,
}

impl IdentifierEvidence {
    pub(crate) fn new(query: &str) -> Self {
        let query = query.trim();
        let versions: HashSet<String> = query_release_versions(query).map(str::to_owned).collect();
        // Bare identifier lookup already ranks exact matches above partial
        // symbolic siblings. Keep that contract for ordinary symbols while
        // still enforcing explicit release versions.
        if is_explicit_identifier(query.strip_prefix("::").unwrap_or(query)) {
            return Self {
                identifiers: Vec::new(),
                versions,
            };
        }
        let mut identifiers: Vec<IdentifierConstraint> = Vec::new();
        let add = |identifiers: &mut Vec<IdentifierConstraint>,
                   identifier: &str,
                   swap_hyphen_underscore: bool| {
            let text = identifier.to_ascii_lowercase();
            if let Some(existing) = identifiers.iter_mut().find(|item| item.text == text) {
                existing.swap_hyphen_underscore |= swap_hyphen_underscore;
            } else {
                identifiers.push(IdentifierConstraint {
                    text,
                    swap_hyphen_underscore,
                });
            }
        };
        for token in query.split(|ch: char| !is_identifier_char(ch) && ch != ':') {
            let token = token.trim_matches(':');
            if is_explicit_identifier(token) {
                let swap = !token.contains("::")
                    && uuid::Uuid::parse_str(token).is_err()
                    && (token.contains('_') || token.contains('-'));
                add(&mut identifiers, token, swap);
            }
        }
        // Single backticks can make a short symbol explicit. Unmatched or
        // adjacent ticks and multi-word spans do not supply that signal.
        let single_tick = |at: usize| {
            (at == 0 || query.as_bytes()[at - 1] != b'`')
                && (at + 1 == query.len() || query.as_bytes()[at + 1] != b'`')
        };
        let mut delimiters = query.match_indices('`');
        while let (Some((start, _)), Some((end, _))) = (delimiters.next(), delimiters.next()) {
            let symbol = &query[start + 1..end];
            if single_tick(start)
                && single_tick(end)
                && !symbol.is_empty()
                && symbol.bytes().any(|byte| byte.is_ascii_alphabetic())
                && symbol.chars().all(|ch| is_identifier_char(ch) || ch == ':')
            {
                let swap = !symbol.contains("::")
                    && uuid::Uuid::parse_str(symbol).is_err()
                    && (symbol.contains('_') || symbol.contains('-'));
                add(&mut identifiers, symbol, swap);
            }
        }
        // Quoted references are weaker than explicit code. Adding one as
        // an alternative must never let a missing explicit symbol through.
        if identifiers.is_empty() {
            for (open, close) in [('“', '”'), ('"', '"')] {
                let mut rest = query;
                while let Some((_, after)) = rest.split_once(open) {
                    let Some((body, tail)) = after.split_once(close) else {
                        break;
                    };
                    if let Some(reference) = quoted_tracking_reference(body) {
                        add(&mut identifiers, reference, false);
                    }
                    rest = tail;
                }
            }
        }
        Self {
            identifiers,
            versions,
        }
    }

    pub(crate) fn has_explicit_constraint(&self) -> bool {
        !self.identifiers.is_empty() || !self.versions.is_empty()
    }

    pub(crate) fn requires_exact_scope(&self) -> bool {
        !self.versions.is_empty()
    }

    pub(crate) fn matches(&self, entry: &MemoryEntry) -> bool {
        let mut object_found = self.identifiers.is_empty();
        let mut version_found = self.versions.is_empty();
        if object_found && version_found {
            return true;
        }
        // Multiple requested objects or versions are alternatives within each
        // constraint class; object and release-version classes are independent
        // constraints and may match across different fields.
        [
            entry.id.as_str(),
            entry.path.as_str(),
            entry.topic.as_str(),
            entry.summary.as_str(),
            entry.text.as_str(),
        ]
        .into_iter()
        .chain(entry.keywords.iter().map(String::as_str))
        .chain(entry.entities.iter().map(String::as_str))
        .any(|field| {
            object_found = object_found
                || self
                    .identifiers
                    .iter()
                    .any(|identifier| contains_identifier(field, identifier));
            version_found = version_found
                || entry_release_versions(field).any(|version| self.versions.contains(version));
            object_found && version_found
        })
    }
}

// Accept a whole reference, optionally preceded by one CJK label.
// Both components must be long enough to survive symbolic tokenization.
fn quoted_tracking_reference(body: &str) -> Option<&str> {
    let body = body.trim_matches([' ', '\t']);
    let reference = match body.split_once([' ', '\t']) {
        Some((label, rest)) if label.chars().all(is_cjk) => rest.trim_start_matches([' ', '\t']),
        Some(_) => return None,
        None => body,
    };
    let (prefix, number) = reference.split_once('-')?;
    (prefix.len() >= 2
        && number.len() >= 2
        && prefix.bytes().all(|b| b.is_ascii_uppercase())
        && number.bytes().all(|b| b.is_ascii_digit()))
    .then_some(reference)
}

fn is_identifier_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')
}

/// Iterate non-URL prose byte ranges of `text` so URL query/path tags such as
/// `https://example.test/?tag=v1.2.3` do not manufacture standalone release
/// constraints while adjacent prose (`<https://example.test>发布v1.2.3` or
/// `[note](https://example.test)v1.2.3`) remains visible.
fn non_url_byte_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find("://") {
        let colon_pos = cursor + rel;
        let mut scheme_start = colon_pos;
        while scheme_start > cursor {
            let prev = text.as_bytes()[scheme_start - 1];
            if prev.is_ascii_alphanumeric() || matches!(prev, b'+' | b'-' | b'.') {
                scheme_start -= 1;
            } else {
                break;
            }
        }
        if scheme_start == colon_pos || !text.as_bytes()[scheme_start].is_ascii_alphabetic() {
            let step = colon_pos + 3;
            ranges.push((cursor, step));
            cursor = step;
            continue;
        }
        if scheme_start > cursor {
            ranges.push((cursor, scheme_start));
        }
        let after_scheme = colon_pos + 3;
        let mut url_end = text.len();
        let mut in_host = true;
        let mut paren_depth = 0usize;
        for (off, ch) in text[after_scheme..].char_indices() {
            let pos = after_scheme + off;
            if ch.is_whitespace()
                || ch.is_control()
                || matches!(
                    ch,
                    '<' | '>'
                        | '"'
                        | '`'
                        | '，'
                        | '。'
                        | '；'
                        | '：'
                        | '（'
                        | '）'
                        | '【'
                        | '】'
                        | '《'
                        | '》'
                        | '、'
                        | '！'
                        | '？'
                        | '“'
                        | '”'
                        | '‘'
                        | '’'
                )
            {
                url_end = pos;
                break;
            }
            if ch == '(' {
                paren_depth += 1;
                continue;
            }
            if ch == ')' {
                if paren_depth > 0 {
                    paren_depth -= 1;
                    continue;
                }
                url_end = pos;
                break;
            }
            if in_host {
                if matches!(ch, '/' | '?' | '#') {
                    in_host = false;
                } else if !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | ':' | '[' | ']'))
                {
                    url_end = pos;
                    break;
                }
            }
        }
        cursor = url_end;
    }
    if cursor < text.len() {
        ranges.push((cursor, text.len()));
    }
    ranges
}

fn non_url_spans(text: &str) -> Vec<&str> {
    non_url_byte_ranges(text)
        .into_iter()
        .map(|(start, end)| &text[start..end])
        .collect()
}

fn parse_three_part_version(digits: &str) -> Option<&str> {
    let digits = digits.strip_suffix('.').unwrap_or(digits);
    let mut parts = digits.split('.');
    for _ in 0..3 {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    parts.next().is_none().then_some(digits)
}

fn is_version_token_delimiter(ch: char) -> bool {
    is_cjk(ch)
        || !(ch.is_alphanumeric() || matches!(ch, '_' | '-' | '+' | '.' | '/' | '#' | '@' | ':'))
}

/// If `token` ends with an explicit `vX.Y.Z` release version (optionally after
/// a `:` prefix and/or followed by a trailing `:`), return the byte offset of
/// the `vX.Y.Z` portion within `token` and the normalized `X.Y.Z` digits.
fn query_release_version_part(token: &str) -> Option<(usize, &str)> {
    let trimmed = token.strip_suffix(':').unwrap_or(token);
    let (offset, rhs) = match trimmed.rsplit_once(':') {
        Some((lhs, rhs)) => (lhs.len() + 1, rhs),
        None => (0, trimmed),
    };
    let digits = rhs.strip_prefix(['v', 'V'])?;
    Some((offset, parse_three_part_version(digits)?))
}

fn query_release_versions(text: &str) -> impl Iterator<Item = &str> {
    non_url_spans(text)
        .into_iter()
        .flat_map(|span| span.split(is_version_token_delimiter))
        .filter_map(|token| query_release_version_part(token).map(|(_, version)| version))
}

/// Returns `text` with explicit query release versions (`vX.Y.Z`) blanked to a
/// space so mixed-query technical-subject detectors do not treat single-digit
/// version components (such as `2` or `3` in `v1.2.3`) as disqualifying short
/// terms or separate subjects. Release boundaries remain enforced by
/// [`IdentifierEvidence`].
pub(crate) fn strip_query_release_versions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (range_start, range_end) in non_url_byte_ranges(text) {
        if range_start > cursor {
            out.push_str(&text[cursor..range_start]);
        }
        let span = &text[range_start..range_end];
        let mut span_cursor = 0usize;
        let mut tok_start: Option<usize> = None;
        for (off, ch) in span.char_indices() {
            if is_version_token_delimiter(ch) {
                if let Some(start) = tok_start.take() {
                    let token = &span[start..off];
                    if let Some((ver_offset, _)) = query_release_version_part(token) {
                        out.push_str(&span[span_cursor..start + ver_offset]);
                        out.push(' ');
                        span_cursor = off;
                    }
                }
            } else if tok_start.is_none() {
                tok_start = Some(off);
            }
        }
        if let Some(start) = tok_start {
            let token = &span[start..];
            if let Some((ver_offset, _)) = query_release_version_part(token) {
                out.push_str(&span[span_cursor..start + ver_offset]);
                out.push(' ');
                span_cursor = span.len();
            }
        }
        out.push_str(&span[span_cursor..]);
        cursor = range_end;
    }
    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }
    out
}

fn entry_release_versions(text: &str) -> impl Iterator<Item = &str> {
    non_url_spans(text)
        .into_iter()
        .flat_map(|span| span.split(is_version_token_delimiter))
        .filter_map(|token| {
            let token = token.strip_suffix(':').unwrap_or(token);
            let digits = match token.rsplit_once(':') {
                Some((_, rhs)) => rhs.strip_prefix(['v', 'V'])?,
                None => token.strip_prefix(['v', 'V']).unwrap_or(token),
            };
            parse_three_part_version(digits)
        })
}

fn is_explicit_identifier(token: &str) -> bool {
    let component =
        |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric());
    if token.contains('_')
        && token
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic())
        && token.split('_').all(component)
    {
        return true;
    }
    if token.contains('-')
        && token
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic())
        && token.bytes().any(|byte| byte.is_ascii_digit())
        && token.split('-').count() >= 3
        && token.split('-').all(component)
    {
        return true;
    }
    if token.contains("::")
        && token.split("::").all(|part| {
            part.bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphabetic())
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
    {
        return true;
    }
    if uuid::Uuid::parse_str(token).is_ok() {
        return true;
    }
    // At least three camel-case components: QuartzLedgerCutover qualifies;
    // GitHub, OpenAI, PowerShell and sentence-initial words do not.
    component(token)
        && token
            .as_bytes()
            .windows(2)
            .filter(|pair| pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase())
            .take(2)
            .count()
            == 2
}

fn identifier_bytes_match(
    field_span: &[u8],
    id_bytes: &[u8],
    swap_hyphen_underscore: bool,
) -> bool {
    if !swap_hyphen_underscore {
        return field_span.eq_ignore_ascii_case(id_bytes);
    }
    field_span.len() == id_bytes.len()
        && field_span
            .iter()
            .zip(id_bytes.iter())
            .all(|(&a, &b)| match (a, b) {
                (b'_' | b'-', b'_' | b'-') => true,
                _ => a.eq_ignore_ascii_case(&b),
            })
}

fn contains_identifier(field: &str, constraint: &IdentifierConstraint) -> bool {
    let identifier = constraint.text.as_str();
    let bytes = field.as_bytes();
    let qualified = identifier.contains("::");
    bytes
        .windows(identifier.len())
        .enumerate()
        .any(|(start, span)| {
            identifier_bytes_match(
                span,
                identifier.as_bytes(),
                constraint.swap_hyphen_underscore,
            ) && (start == 0 || !is_identifier_char(bytes[start - 1] as char))
                && (start + span.len() == bytes.len()
                    || !is_identifier_char(bytes[start + span.len()] as char))
                && (!qualified
                    || ((!bytes[..start].ends_with(b"::")
                        // A standalone :: is a global qualifier, not another
                        // namespace component before the requested name.
                        || field[..start - 2].chars().next_back().is_none_or(|ch| {
                            !ch.is_alphanumeric() && !matches!(ch, '_' | '-' | ':')
                        }))
                        && !bytes[start + span.len()..].starts_with(b"::")))
        })
}

/// Up to this many distinct query tokens, the per-call matched flags stay on
/// the stack.
const SYMBOLIC_MATCHED_INLINE_MAX: usize = 16;

/// Number of leading bytes [`token_key`] covers.
const TOKEN_KEY_BYTES: usize = 8;

/// First [`TOKEN_KEY_BYTES`] bytes of a token, little-endian and zero-padded.
/// Together with the byte length this identifies every token that fits — one
/// CJK character, or almost any Latin word — as a single integer compare.
#[inline]
fn token_key(bytes: &[u8]) -> u64 {
    let mut key = 0_u64;
    for (index, &byte) in bytes.iter().take(TOKEN_KEY_BYTES).enumerate() {
        key |= u64::from(byte) << (8 * index);
    }
    key
}

/// Slot of `key`'s probe sequence to start at. Multiplication only mixes
/// upwards, so the high half is folded back down before the low bits select
/// a slot. Tokens are the caller's own query words, so this needs speed, not
/// collision resistance.
#[inline]
fn token_slot(key: u64) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let hash = key.wrapping_mul(K);
    hash ^ (hash >> 32)
}

/// A query pre-tokenized once for symbolic (bag-of-words) scoring.
///
/// This is the single implementation behind [`symbolic_score`],
/// [`symbolic_score_entry`], the `tachi_symbolic_score` SQLite function and
/// the final ranker, so candidate selection and ranking cannot drift
/// (tachi#1144). The score is `distinct query tokens present in the entry /
/// distinct query tokens`, the same set-intersection count as before, but it
/// is computed by streaming each field's tokens against the query set and
/// stops as soon as every query token has been seen. No per-entry token set
/// is built.
pub(crate) struct SymbolicQuery {
    /// Distinct query tokens, in first-occurrence order.
    tokens: Vec<String>,
    /// [`token_key`] and byte length of each entry in `tokens`.
    keys: Vec<u64>,
    lens: Vec<usize>,
    /// Open-addressed token index: `slots[i]` holds a token's index into
    /// `tokens` plus one, or 0 when the slot is empty. At most half the slots
    /// are used, so a probe sequence always reaches an empty slot.
    slots: Vec<u32>,
}

impl SymbolicQuery {
    pub(crate) fn new(query: &str) -> Self {
        let mut tokens: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for token in tokenize(query) {
            if seen.insert(token.clone()) {
                tokens.push(token);
            }
        }
        Self::from_tokens(tokens)
    }

    fn from_tokens(tokens: Vec<String>) -> Self {
        let slot_count = tokens.len().saturating_mul(2).next_power_of_two().max(4);
        let mut this = Self {
            keys: tokens
                .iter()
                .map(|token| token_key(token.as_bytes()))
                .collect(),
            lens: tokens.iter().map(|token| token.len()).collect(),
            tokens,
            slots: vec![0; slot_count],
        };
        for index in 0..this.tokens.len() {
            // Tokens are distinct, so this is the first empty slot.
            let slot = this.slot_of(&this.tokens[index], this.keys[index]);
            this.slots[slot] = index as u32 + 1;
        }
        this
    }

    /// Keep the marker intact in the SQL pre-cap scorer and final ranker.
    /// Ordinary tokenization never produces a token beginning with '#'.
    pub(crate) fn for_retrieval(query: &str) -> Self {
        match crate::noise::short_number_reference(query) {
            Some(reference) => Self::from_tokens(vec![reference.to_string()]),
            None => Self::new(query),
        }
    }

    pub(crate) fn number_reference(&self) -> Option<&str> {
        self.tokens
            .first()
            .map(String::as_str)
            .filter(|t| t.starts_with('#'))
    }

    /// Number of distinct query tokens: the score's denominator.
    pub(crate) fn distinct_token_count(&self) -> usize {
        self.tokens.len()
    }

    /// Slot holding `token`, or the first empty slot on its probe sequence.
    /// `key` is `token`'s [`token_key`].
    fn slot_of(&self, token: &str, key: u64) -> usize {
        let mask = self.slots.len() - 1;
        let mut slot = token_slot(key) as usize & mask;
        let bytes = token.as_bytes();
        let len = bytes.len();
        while let Some(index) = self.slots[slot].checked_sub(1) {
            let index = index as usize;
            // Key and length together identify every token that fits in the
            // key; only longer ones compare their remaining bytes.
            if self.keys[index] == key
                && self.lens[index] == len
                && (len <= TOKEN_KEY_BYTES
                    || self.tokens[index].as_bytes()[TOKEN_KEY_BYTES..] == bytes[TOKEN_KEY_BYTES..])
            {
                break;
            }
            slot = (slot + 1) & mask;
        }
        slot
    }

    fn position(&self, token: &str) -> Option<usize> {
        let stored = self.slots[self.slot_of(token, token_key(token.as_bytes()))];
        (stored != 0).then(|| stored as usize - 1)
    }

    pub(crate) fn score_entry(&self, entry: &MemoryEntry) -> f64 {
        self.score_fields(
            &[
                entry.id.as_str(),
                entry.path.as_str(),
                entry.topic.as_str(),
                entry.summary.as_str(),
                entry.text.as_str(),
            ],
            entry.keywords.iter().map(String::as_str),
            entry.entities.iter().map(String::as_str),
        )
    }

    pub(crate) fn score_fields<'k, 'e>(
        &self,
        fields: &[&str],
        keywords: impl IntoIterator<Item = &'k str>,
        entities: impl IntoIterator<Item = &'e str>,
    ) -> f64 {
        if let Some(reference) = self.number_reference() {
            // A project name may precede '#'. Keep a Han suffix or punctuation,
            // but reject a longer number and ASCII identifier continuations.
            let matches = |field: &str| {
                field.match_indices(reference).any(|(i, _)| {
                    field
                        .as_bytes()
                        .get(i + reference.len())
                        .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
                })
            };
            let found = fields.iter().copied().any(matches)
                || keywords.into_iter().any(matches)
                || entities.into_iter().any(matches);
            return f64::from(found);
        }
        let total = self.tokens.len();
        if total == 0 {
            return 0.0;
        }
        let mut matched_inline = [false; SYMBOLIC_MATCHED_INLINE_MAX];
        let mut matched_heap: Vec<bool>;
        let matched: &mut [bool] = if total <= matched_inline.len() {
            &mut matched_inline[..total]
        } else {
            matched_heap = vec![false; total];
            &mut matched_heap
        };
        let mut remaining = total;
        let mut mark = |token: &str| {
            if let Some(i) = self.position(token) {
                if !matched[i] {
                    matched[i] = true;
                    remaining -= 1;
                }
            }
            remaining > 0
        };
        // Every `break` below means all query tokens are already matched, so
        // the rest of the entry cannot change the overlap.
        'scan: {
            for field in fields {
                if !for_each_token(field, &mut mark) {
                    break 'scan;
                }
            }
            for keyword in keywords {
                if !for_each_token(keyword, &mut mark) {
                    break 'scan;
                }
            }
            for entity in entities {
                let trimmed = entity.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if !for_each_token(trimmed, &mut mark) {
                    break 'scan;
                }
                // The whole entity is also a token, lowercased ASCII-only.
                if !mark(&trimmed.to_ascii_lowercase()) {
                    break 'scan;
                }
            }
        }
        let overlap = total - remaining;
        (overlap as f64) / (total.max(1) as f64)
    }
}

/// Compute a normalised query-token recall score [0, 1].
/// Measures what fraction of query tokens appear in the entry's text/keywords/entities.
pub fn symbolic_score(
    query: &str,
    entry_text: &str,
    keywords: &[String],
    entities: &[String],
) -> f64 {
    SymbolicQuery::new(query).score_fields(
        &[entry_text],
        keywords.iter().map(String::as_str),
        entities.iter().map(String::as_str),
    )
}

pub fn symbolic_score_entry(query: &str, entry: &MemoryEntry) -> f64 {
    SymbolicQuery::new(query).score_entry(entry)
}

/// Scores the text columns stored in SQLite with exactly the token semantics
/// used by [`symbolic_score_entry`]. The symbolic candidate query calls this
/// through a SQLite scalar function before applying its cap, so a LIKE
/// substring cannot outrank an exact token match (tachi#1144).
pub(crate) fn symbolic_score_stored_entry(
    query: &SymbolicQuery,
    fields: &[&str; 5],
    keywords_json: &str,
    entities_json: &str,
) -> f64 {
    // This runs once per candidate row, so the arrays are borrowed rather
    // than decoded while they hold no escape sequence.
    if let (Ok(keywords), Ok(entities)) = (
        json_string_elements(keywords_json),
        json_string_elements(entities_json),
    ) {
        return query.score_fields(fields, keywords, entities);
    }
    let keywords = serde_json::from_str::<Vec<String>>(keywords_json).unwrap_or_default();
    let entities = serde_json::from_str::<Vec<String>>(entities_json).unwrap_or_default();
    query.score_fields(
        fields,
        keywords.iter().map(String::as_str),
        entities.iter().map(String::as_str),
    )
}

/// Strings of a JSON string array, borrowed from `text`. Invalid JSON is an
/// empty list, which is what decoding it to `Vec<String>` falls back to.
/// `Err` when a string holds an escape sequence, whose text only decoding
/// can give.
pub(super) fn json_string_elements(text: &str) -> Result<Vec<&str>, ()> {
    let bytes = text.as_bytes();
    let skip_whitespace = |mut at: usize| {
        while matches!(bytes.get(at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            at += 1;
        }
        at
    };
    let mut at = skip_whitespace(0);
    let mut elements = Vec::new();
    if bytes.get(at) != Some(&b'[') {
        return Ok(elements);
    }
    at += 1;
    // After a comma only a string may follow: no trailing comma.
    let mut element_required = false;
    loop {
        at = skip_whitespace(at);
        let start = match bytes.get(at) {
            Some(b'"') => at + 1,
            Some(b']') if !element_required => {
                at += 1;
                break;
            }
            _ => return Ok(Vec::new()),
        };
        let mut end = start;
        while !matches!(bytes.get(end), None | Some(b'"' | b'\\') | Some(0..=0x1f)) {
            end += 1;
        }
        match bytes.get(end) {
            Some(b'"') => {}
            Some(b'\\') => return Err(()),
            _ => return Ok(Vec::new()),
        }
        elements.push(&text[start..end]);
        at = skip_whitespace(end + 1);
        match bytes.get(at) {
            Some(b',') => {
                at += 1;
                element_required = true;
            }
            Some(b']') => {
                at += 1;
                break;
            }
            _ => return Ok(Vec::new()),
        }
    }
    // Anything but whitespace after the array makes the document invalid.
    if skip_whitespace(at) == bytes.len() {
        Ok(elements)
    } else {
        Ok(Vec::new())
    }
}

/// The pre-streaming implementation (per-entry `HashSet<String>` of every
/// token), kept only as the reference the differential tests compare
/// [`SymbolicQuery`] against.
#[cfg(test)]
pub(crate) fn symbolic_score_fields_reference(
    query: &str,
    fields: &[&str],
    keywords: &[String],
    entities: &[String],
) -> f64 {
    let query_tokens: HashSet<String> = tokenize(query).into_iter().collect();
    if query_tokens.is_empty() {
        return 0.0;
    }

    let mut text_tokens: HashSet<String> = HashSet::new();
    for field in fields {
        text_tokens.extend(tokenize(field));
    }
    for kw in keywords {
        text_tokens.extend(tokenize(kw));
    }
    for ent in entities {
        let trimmed = ent.trim();
        if trimmed.is_empty() {
            continue;
        }
        text_tokens.extend(tokenize(trimmed));
        text_tokens.insert(trimmed.to_ascii_lowercase());
    }

    let overlap = query_tokens.intersection(&text_tokens).count();
    (overlap as f64) / (query_tokens.len().max(1) as f64)
}

/// A caller-injected, domain-specific precision booster.
///
/// A host project registers matchers through `SearchOptions::precision_matchers`
/// to express "if this (query, entry) pair is an exact match in my domain,
/// multiply its hybrid score". The engine never inspects the domain — it only
/// applies whatever boost a matcher returns, under the same RRF clamp and
/// symbolic-floor mechanics as the generic id-like boost.
pub trait PrecisionMatcher: Send + Sync {
    /// Return `Some(boost)` (expected `>= 1.0`) when `entry` is an exact
    /// precision match for `query` in this matcher's domain; `None` to abstain.
    fn boost(&self, query: &str, entry: &MemoryEntry) -> Option<f64>;

    /// Whether [`boost`](Self::boost) reads `entry.vector`. See
    /// [`crate::scorer::DecayPolicy::reads_entry_vector`]: the default `true`
    /// keeps every candidate's embedding loaded during ranking.
    fn reads_entry_vector(&self) -> bool {
        true
    }
}

pub fn is_id_like_exact_query(query: &str) -> bool {
    let query = query.trim();
    if query.len() < 8 || query.chars().any(char::is_whitespace) {
        return false;
    }
    let has_precision_marker = query
        .chars()
        .any(|ch| ch == '_' || ch == '-' || ch == ':' || ch.is_ascii_digit());
    has_precision_marker && tokenize(query).len() >= 2
}

pub fn entry_has_exact_query_token(entry: &MemoryEntry, query: &str) -> bool {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return false;
    }
    if entry.id.to_ascii_lowercase().contains(&query)
        || entry.path.to_ascii_lowercase().contains(&query)
        || entry.topic.to_ascii_lowercase().contains(&query)
        || entry.summary.to_ascii_lowercase().contains(&query)
        || entry.text.to_ascii_lowercase().contains(&query)
    {
        return true;
    }
    entry
        .keywords
        .iter()
        .chain(entry.entities.iter())
        .any(|value| value.to_ascii_lowercase().contains(&query))
}

/// Generic, domain-agnostic precision boost.
///
/// Returns the configured id-like exact-match boost when `query` is a long, structured,
/// identifier-like string that exactly matches a token in `entry`; otherwise
/// `1.0`. Domain-specific boosts are layered on top by the caller via the
/// [`PrecisionMatcher`] list on `SearchOptions` — see the precision-boost loop
/// in `hybrid_search`.
pub fn generic_precision_multiplier(query: &str, entry: &MemoryEntry) -> f64 {
    generic_precision_multiplier_impl(is_id_like_exact_query(query), query, entry)
}

/// Same as [`generic_precision_multiplier`], but takes a precomputed
/// `is_id_like` so the query-constant `is_id_like_exact_query` check (which
/// tokenizes and allocates) isn't repeated for every candidate in the search
/// hot loop.
pub(crate) fn generic_precision_multiplier_impl(
    is_id_like: bool,
    query: &str,
    entry: &MemoryEntry,
) -> f64 {
    // tachi#1585 D5: pure default, not the process-wide `RecallConfig::get()`.
    // This helper takes no `MemoryStore`/`SearchOptions` to draw a
    // host-injected policy from; the crate's hot search path calls
    // `generic_precision_multiplier_impl_with_config` directly with an
    // explicit config (`search/ranking.rs`), so this default is reached only
    // by the standalone `generic_precision_multiplier` convenience API.
    generic_precision_multiplier_impl_with_config(
        is_id_like,
        query,
        entry,
        &RecallConfig::default(),
    )
}

pub(crate) fn generic_precision_multiplier_impl_with_config(
    is_id_like: bool,
    query: &str,
    entry: &MemoryEntry,
    recall_config: &RecallConfig,
) -> f64 {
    if is_id_like && entry_has_exact_query_token(entry, query) {
        recall_config.id_like_exact_match_boost
    } else {
        1.0
    }
}

/// Literal boundary-checked constraint for a compound hyphen/underscore span
/// that contains a short (1-char) ASCII alphanumeric subsegment alongside a
/// multi-character alphabetic segment (such as `voyage-4` or `rerank-3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompoundSpanConstraint {
    canonical_hyphen: String,
    canonical_underscore: String,
}

impl CompoundSpanConstraint {
    pub(crate) fn canonical(&self) -> &str {
        &self.canonical_hyphen
    }

    pub(crate) fn fts_clause(&self) -> String {
        format!(
            r#"("{}" OR "{}")"#,
            self.canonical_hyphen, self.canonical_underscore
        )
    }

    pub(crate) fn matches_fields<'a>(&self, fields: impl IntoIterator<Item = &'a str>) -> bool {
        let constraint = IdentifierConstraint {
            text: self.canonical_hyphen.clone(),
            swap_hyphen_underscore: true,
        };
        fields
            .into_iter()
            .any(|field| contains_identifier(field, &constraint))
    }

    pub(crate) fn matches_entry(&self, entry: &MemoryEntry) -> bool {
        self.matches_fields(
            [
                entry.id.as_str(),
                entry.path.as_str(),
                entry.topic.as_str(),
                entry.summary.as_str(),
                entry.text.as_str(),
            ]
            .into_iter()
            .chain(entry.keywords.iter().map(String::as_str))
            .chain(entry.entities.iter().map(String::as_str)),
        )
    }
}

/// Shared classification for non-CJK identifier spans across mixed-subject
/// scoring, FTS rescue, and multi-concept bilingual translation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NonCjkSpan {
    Empty,
    StandaloneShort,
    PlainWord(String),
    CompoundShortSegment(CompoundSpanConstraint),
    MultiPartWords(Vec<String>),
}

pub(crate) fn classify_non_cjk_span(raw_span: &str) -> NonCjkSpan {
    let trimmed = raw_span.trim_matches(['-', '_']);
    if trimmed.is_empty() {
        return NonCjkSpan::Empty;
    }
    if !trimmed.contains(['-', '_']) {
        if trimmed.len() == 1 && trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return NonCjkSpan::StandaloneShort;
        }
        return NonCjkSpan::PlainWord(trimmed.to_ascii_lowercase());
    }
    let mut has_empty = false;
    let mut has_single = false;
    let mut has_multi_alpha = false;
    let mut parts: Vec<String> = Vec::new();
    for part in trimmed.split(['-', '_']) {
        if part.is_empty() {
            has_empty = true;
            continue;
        }
        if part.len() == 1 && part.bytes().all(|b| b.is_ascii_alphanumeric()) {
            has_single = true;
        } else if part.len() >= 2 && part.bytes().any(|b| b.is_ascii_alphabetic()) {
            has_multi_alpha = true;
        }
        parts.push(part.to_ascii_lowercase());
    }
    if has_single && (has_empty || !has_multi_alpha) {
        return NonCjkSpan::StandaloneShort;
    }
    if has_single {
        return NonCjkSpan::CompoundShortSegment(CompoundSpanConstraint {
            canonical_hyphen: parts.join("-"),
            canonical_underscore: parts.join("_"),
        });
    }
    let multi_parts: Vec<String> = parts.into_iter().filter(|part| part.len() >= 2).collect();
    if multi_parts.is_empty() {
        NonCjkSpan::Empty
    } else {
        NonCjkSpan::MultiPartWords(multi_parts)
    }
}

pub(crate) fn for_each_non_cjk_span(text: &str) -> impl Iterator<Item = NonCjkSpan> + '_ {
    text.split(|ch: char| !is_identifier_char(ch))
        .map(classify_non_cjk_span)
}

struct MixedSubjectUnit {
    literal: SymbolicQuery,
    aliases: Vec<SymbolicQuery>,
    compound_literal: Option<CompoundSpanConstraint>,
}

impl MixedSubjectUnit {
    fn from_tokens(tokens: &[String]) -> Self {
        let joined = tokens.join(" ");
        let aliases = if let [single] = tokens {
            crate::search::token_expansion_variants(single)
                .iter()
                .map(|parts| SymbolicQuery::new(&parts.join(" ")))
                .collect()
        } else {
            Vec::new()
        };
        Self {
            literal: SymbolicQuery::new(&joined),
            aliases,
            compound_literal: None,
        }
    }

    fn from_compound(constraint: CompoundSpanConstraint) -> Self {
        Self {
            literal: SymbolicQuery::new(""),
            aliases: Vec::new(),
            compound_literal: Some(constraint),
        }
    }

    fn matches(&self, entry: &MemoryEntry) -> bool {
        if let Some(constraint) = &self.compound_literal {
            return constraint.matches_entry(entry);
        }
        self.literal.score_entry(entry) == 1.0
            || self
                .aliases
                .iter()
                .any(|alias| alias.score_entry(entry) == 1.0)
    }
}

fn is_mixed_ascii_connector(token: &str) -> bool {
    matches!(
        token,
        "in" | "on"
            | "at"
            | "to"
            | "of"
            | "by"
            | "or"
            | "as"
            | "is"
            | "be"
            | "an"
            | "vs"
            | "the"
            | "for"
            | "and"
            | "via"
            | "with"
            | "from"
            | "into"
    )
}

/// Multi-span non-CJK subject units of a mixed CJK query (2..=4 independent
/// ASCII/technical spans, such as `<product> + <feature>` in Chinese prose).
///
/// A single snake_case or kebab-case identifier (`recall_eval_gate`) is one
/// span and deliberately returns `None`; this activates only when the query
/// names at least two independent non-CJK subject units.
pub struct MixedNonCjkSubject {
    units: Vec<MixedSubjectUnit>,
    cjk_pairs: HashSet<String>,
}

impl MixedNonCjkSubject {
    pub fn new(query: &str) -> Option<Self> {
        if !query.chars().any(is_cjk) || crate::noise::short_number_reference(query).is_some() {
            return None;
        }
        let subject_query = strip_query_release_versions(query);

        enum PendingUnit {
            Words { key: String, tokens: Vec<String> },
            Compound(CompoundSpanConstraint),
        }

        let mut pending: Vec<PendingUnit> = Vec::new();
        for span in for_each_non_cjk_span(&subject_query) {
            match span {
                NonCjkSpan::Empty => continue,
                NonCjkSpan::StandaloneShort => return None,
                NonCjkSpan::PlainWord(word) => {
                    let mut toks = Vec::new();
                    for tok in tokenize(&word) {
                        if !tok.chars().any(is_cjk) && !toks.contains(&tok) {
                            toks.push(tok);
                        }
                    }
                    if toks.is_empty() || (toks.len() == 1 && is_mixed_ascii_connector(&toks[0])) {
                        continue;
                    }
                    let already_seen = pending.iter().any(|existing| match existing {
                        PendingUnit::Words { key, tokens } => key == &word || tokens == &toks,
                        PendingUnit::Compound(_) => false,
                    });
                    if !already_seen {
                        pending.push(PendingUnit::Words {
                            key: word,
                            tokens: toks,
                        });
                    }
                }
                NonCjkSpan::MultiPartWords(parts) => {
                    let key = parts.join("-");
                    let mut toks = Vec::new();
                    for tok in tokenize(&key) {
                        if !tok.chars().any(is_cjk) && !toks.contains(&tok) {
                            toks.push(tok);
                        }
                    }
                    if toks.is_empty() {
                        continue;
                    }
                    let already_seen = pending.iter().any(|existing| match existing {
                        PendingUnit::Words {
                            key: existing_key, ..
                        } => existing_key == &key,
                        PendingUnit::Compound(_) => false,
                    });
                    if !already_seen {
                        pending.push(PendingUnit::Words { key, tokens: toks });
                    }
                }
                NonCjkSpan::CompoundShortSegment(constraint) => {
                    let already_seen = pending.iter().any(|existing| match existing {
                        PendingUnit::Compound(c) => c.canonical() == constraint.canonical(),
                        PendingUnit::Words { .. } => false,
                    });
                    if !already_seen {
                        pending.push(PendingUnit::Compound(constraint));
                    }
                }
            }
            if pending.len() > 4 {
                return None;
            }
        }
        if pending.len() < 2 {
            return None;
        }
        let total_tokens: usize = pending
            .iter()
            .map(|unit| match unit {
                PendingUnit::Words { tokens, .. } => tokens.len(),
                PendingUnit::Compound(c) => tokenize(c.canonical()).len(),
            })
            .sum();
        if total_tokens > 6 {
            return None;
        }
        let chars: Vec<char> = query.chars().collect();
        let cjk_pairs: HashSet<String> = chars
            .windows(2)
            .filter(|pair| pair[0] != pair[1] && is_cjk(pair[0]) && is_cjk(pair[1]))
            .map(|pair| pair.iter().collect())
            .collect();
        let units = pending
            .into_iter()
            .map(|unit| match unit {
                PendingUnit::Words { tokens, .. } => MixedSubjectUnit::from_tokens(&tokens),
                PendingUnit::Compound(constraint) => MixedSubjectUnit::from_compound(constraint),
            })
            .collect();
        Some(Self { units, cjk_pairs })
    }

    pub fn unit_count(&self) -> usize {
        self.units.len()
    }

    pub fn matched_units(&self, entry: &MemoryEntry) -> usize {
        self.units.iter().filter(|unit| unit.matches(entry)).count()
    }

    /// Count distinct 2-Han query bigrams present in `entry`.
    pub fn cjk_pair_matches(&self, entry: &MemoryEntry) -> usize {
        if self.cjk_pairs.is_empty() {
            return 0;
        }
        let fields: Vec<&str> = [
            entry.id.as_str(),
            entry.path.as_str(),
            entry.topic.as_str(),
            entry.summary.as_str(),
            entry.text.as_str(),
        ]
        .into_iter()
        .chain(entry.keywords.iter().map(String::as_str))
        .chain(entry.entities.iter().map(String::as_str))
        .collect();
        self.cjk_pairs
            .iter()
            .filter(|pair| fields.iter().any(|field| field.contains(pair.as_str())))
            .count()
    }

    /// Pure non-CJK entries remain eligible for cross-lingual full-subject
    /// matches, while CJK entries must share at least one 2-Han bigram when the
    /// query carries Chinese phrases so off-topic Chinese notes cannot hijack
    /// multi-span ASCII boosts.
    pub fn cjk_coherent(&self, entry: &MemoryEntry) -> bool {
        if self.cjk_pairs.len() < 2 {
            return true;
        }
        let fields: Vec<&str> = [
            entry.id.as_str(),
            entry.path.as_str(),
            entry.topic.as_str(),
            entry.summary.as_str(),
            entry.text.as_str(),
        ]
        .into_iter()
        .chain(entry.keywords.iter().map(String::as_str))
        .chain(entry.entities.iter().map(String::as_str))
        .collect();
        if !fields.iter().any(|field| field.chars().any(is_cjk)) {
            return true;
        }
        self.cjk_pairs
            .iter()
            .any(|pair| fields.iter().any(|field| field.contains(pair.as_str())))
    }

    pub fn satisfies_subject(&self, entry: &MemoryEntry) -> bool {
        self.matched_units(entry) == self.units.len() && self.cjk_coherent(entry)
    }
}
