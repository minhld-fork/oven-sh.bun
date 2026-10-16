//! How a pattern in which a group crosses a path separator becomes components for the walker.

use crate::glob_walker::{Component, SyntaxHint};
use crate::matcher::{Dots, Shape, Token};
use bun_core::env::IS_WINDOWS;
use bun_core::strings;

/// What `{`, `(`, `[` and `\` have opened before a byte of a pattern. It does not read the groups: see `ForkPlan`.
#[derive(Default)]
pub(crate) struct Brackets {
    /// One bit for each open bracket, the innermost lowest: 1 for `(`.
    kinds: u64,
    depth: u32,
    /// The bytes before this index are in a class or escaped.
    skip_until: u32,
    /// A closer did not fit its opener, or `kinds` is full. From then on, every byte may be in a group.
    is_unsure: bool,
}

impl Brackets {
    #[inline(always)]
    pub(crate) fn may_be_open(&self) -> bool {
        self.depth != 0 || self.is_unsure
    }

    #[inline(always)]
    pub(crate) fn read(&mut self, pattern: &[u8], at: u32, c: u8) {
        if at < self.skip_until {
            return;
        }
        match c {
            b'\\' => self.skip_until = at + 2,
            b'[' => {
                if let Some(end) = crate::matcher::class_end(pattern, at as usize) {
                    self.skip_until = u32::try_from(end).expect("int cast");
                }
            }
            b'{' | b'(' => {
                self.is_unsure |= self.depth >= u64::BITS;
                self.kinds = (self.kinds << 1) | u64::from(c == b'(');
                self.depth += 1;
            }
            b'}' | b')' if self.depth != 0 => {
                if self.kinds & 1 == u64::from(c == b')') {
                    self.kinds >>= 1;
                    self.depth -= 1;
                } else {
                    self.is_unsure = true;
                }
            }
            _ => {}
        }
    }
}

/// Where the components of a pattern fork: at the first group that crosses a separator, if there is one.
pub(crate) enum Forks {
    Unknown,
    Nowhere,
    At(Box<ForkPlan>),
}

impl Forks {
    #[inline(always)]
    pub(crate) fn starts_at(&self, start_byte: u32) -> bool {
        matches!(self, Forks::At(plan) if plan.from == start_byte)
    }

    /// Builds the components from `start_byte` on, if the fork is there.
    #[cold]
    pub(crate) fn build(
        &mut self,
        pattern: &[u8],
        start_byte: u32,
        components: &mut Vec<Component>,
        make_component: MakeComponent,
    ) -> Option<Forked> {
        if let Forks::Unknown = self {
            *self = match ForkPlan::of(pattern) {
                Some(plan) => Forks::At(Box::new(plan)),
                None => Forks::Nowhere,
            };
        }
        let Forks::At(plan) = self else {
            return None;
        };
        if plan.from != start_byte {
            return None;
        }
        let gave_up = match ForkBuilder::new(plan, make_component).build(components) {
            Ok(built) => return Some(Forked::Components(built)),
            Err(gave_up) => gave_up,
        };
        let Forks::At(plan) = core::mem::replace(self, Forks::Nowhere) else {
            return None;
        };
        // The tail starts at the first `**`, which reads every directory below it anyway. Then no other component is active with the tail.
        let mut start = start_byte;
        let first_double = (components.iter()).position(|it| it.syntax_hint == SyntaxHint::Double);
        if let Some(first_double) = first_double {
            start = components[first_double].start;
            components.truncate(first_double);
        }
        let mut tail = Component::default();
        (tail.start, tail.len) = (start, as_u32(plan.pattern.len()) - start);
        tail.syntax_hint = SyntaxHint::Tail;
        components.push(tail);
        Some(Forked::Tail(plan, gave_up))
    }
}

/// What `Forks::build` made of the rest of a pattern.
pub(crate) enum Forked {
    Components(Built),
    /// One `SyntaxHint::Tail` component.
    Tail(Box<ForkPlan>, GaveUp),
}

/// What a pattern says from where components cannot say it, for example from a group that repeats across separators.
pub(crate) struct Tail {
    /// The pattern from the path segment that the tail starts with, with `/` for every separator.
    pattern: Box<[u8]>,
    shape: Shape,
    /// The pattern may name a segment that starts with `.`, so hidden directories are read too.
    pub(crate) names_dot: bool,
    /// The pattern can end with a separator, so a directory can match with one after its name.
    ends_with_separator: bool,
    /// The pattern can end with the separator before the tail, so the directory that the tail starts in is a match.
    pub(crate) matches_its_directory: bool,
    /// Index of its component.
    pub(crate) component: u32,
}

impl Tail {
    /// `text` is a pattern from where a path segment starts. `is_after_separator` says if a separator is before it.
    fn new(text: &[u8], is_after_separator: bool, component: u32) -> Tail {
        let mut pattern = Vec::new();
        push_without_negation(&mut pattern, text);
        let shape = Shape::of(&pattern);
        let matches_empty_path =
            crate::matcher::match_prepared::<{ cfg!(windows) }>(&pattern, &shape, b"", Dots::Match)
                .matches();
        // If every part of the tail can match nothing, the separator before it ends the pattern.
        let before: &[u8] = if is_after_separator { b"/" } else { b"" };
        let whole = [before, &pattern[..]].concat();
        let ends_with_separator =
            ends_with_separator(&whole, 0..whole.len(), &Shape::of(&whole), 0);
        Tail {
            names_dot: Tail::names_dot(&pattern),
            ends_with_separator,
            matches_its_directory: ends_with_separator && matches_empty_path,
            component,
            pattern: pattern.into_boxed_slice(),
            shape,
        }
    }

    fn names_dot(pattern: &[u8]) -> bool {
        let mut from = 0;
        while let Some(dot) = strings::index_of_char_pos(pattern, b'.', from) {
            if dot == 0 || matches!(pattern[dot - 1], b'/' | b'{' | b',' | b'(' | b'|' | b'\\') {
                return true;
            }
            from = dot + 1;
        }
        false
    }

    /// Returns true if the tail matches the entry `name` of `dir`, a path from the directory that the tail starts in.
    pub(crate) fn matches(&self, dir: &[u8], name: &[u8], is_dir: bool, dots: Dots) -> bool {
        let mut path: Vec<u8> = Vec::with_capacity(dir.len() + name.len() + 2);
        if !dir.is_empty() {
            path.extend_from_slice(dir);
            path.push(b'/');
        }
        path.extend_from_slice(name);
        let matches = |path: &[u8]| {
            crate::matcher::match_prepared::<{ cfg!(windows) }>(
                &self.pattern,
                &self.shape,
                path,
                dots,
            )
            .matches()
        };
        if matches(&path) {
            return true;
        }
        // A directory also matches with a separator after it.
        path.push(b'/');
        is_dir && self.ends_with_separator && matches(&path)
    }
}

/// Appends `text`, a part of a pattern. Only a `!` that starts a whole pattern negates, but the matcher reads a part as one.
fn push_without_negation(out: &mut Vec<u8>, text: &[u8]) {
    let bangs = crate::matcher::negations(text);
    for _ in 0..bangs {
        out.extend_from_slice(b"\\!");
    }
    out.extend_from_slice(&text[bangs..]);
}

/// Returns true if what `part` of `pattern` matches can end with a separator. It gives up on groups that are nested deep.
fn ends_with_separator(
    pattern: &[u8],
    part: core::ops::Range<usize>,
    shape: &Shape,
    depth: u32,
) -> bool {
    // The last token of `part`, and the one before it if the last one can match nothing.
    let mut tokens: Vec<(Token, usize)> = Vec::new();
    let mut at = part.start;
    while at < part.end {
        let (token, end) = crate::matcher::token_at(pattern, at, shape);
        tokens.push((token, at));
        at = end;
    }
    for &(token, at) in tokens.iter().rev() {
        let Token::Group { first } = token else {
            return token == Token::Literal && pattern[at] == b'/';
        };
        let kind = GroupKind::at(pattern, at);
        if depth >= 64 || kind == GroupKind::Not || shape.is_sequence_at(first) {
            return false;
        }
        let mut alternatives = shape.alternatives_at(first);
        if alternatives.any(|it| ends_with_separator(pattern, it, shape, depth + 1)) {
            return true;
        }
        // A group that can match nothing leaves the end to the token before it.
        let can_be_empty = kind == GroupKind::Optional
            || pattern[at] == b'*'
            || shape.alternatives_at(first).any(|it| it.is_empty());
        if !can_be_empty {
            return false;
        }
    }
    false
}

pub(crate) type MakeComponent = fn(&[u8], u32, u32) -> Option<Component>;

/// The kinds of group that `token_at` finds.
#[derive(Copy, Clone, PartialEq, Eq)]
enum GroupKind {
    /// `{a,b}` and `@(a|b)`
    OneOf,
    /// `?(a|b)`
    Optional,
    /// `+(a|b)` and `*(a|b)`
    Repeated,
    /// `!(a|b)`, which matches within one path segment.
    Not,
}

impl GroupKind {
    fn at(pattern: &[u8], at: usize) -> GroupKind {
        match pattern[at] {
            b'?' => GroupKind::Optional,
            b'+' | b'*' => GroupKind::Repeated,
            b'!' => GroupKind::Not,
            _ => GroupKind::OneOf,
        }
    }
}

/// A pattern with a group that crosses a separator, read for `ForkBuilder`.
pub(crate) struct ForkPlan {
    /// The pattern. On Windows, every `\` in it is a `/`, as it is a separator there and not an escape.
    pattern: Box<[u8]>,
    shape: Shape,
    /// Index where the path segment starts that has the first such group.
    from: u32,
}

impl ForkPlan {
    fn of(written: &[u8]) -> Option<ForkPlan> {
        let mut pattern: Box<[u8]> = Box::from(written);
        if cfg!(windows) {
            for byte in pattern.iter_mut().filter(|byte| **byte == b'\\') {
                *byte = b'/';
            }
        }
        // A leading `!` negates the whole pattern, which no set of components says. The offsets are `u32`.
        if crate::matcher::negations(&pattern) != 0 || pattern.len() >= 1 << 30 {
            return None;
        }
        let shape = Shape::of(&pattern);
        let mut at = 0;
        while at < pattern.len() {
            let (token, end) = crate::matcher::token_at(&pattern, at, &shape);
            if let Token::Group { first } = token
                && crosses_separator(&pattern, first..end - 1, &shape)
            {
                // The segment starts where the splitter last cut, which is at a byte.
                let from = strings::last_index_of_char(&pattern[..at], b'/').map_or(0, |it| it + 1);
                return Some(ForkPlan {
                    from: u32::try_from(from).expect("int cast"),
                    pattern,
                    shape,
                });
            }
            at = end;
        }
        None
    }
}

/// Returns true if `part` of `pattern`, the inside of a group, has a separator or a `**` at any depth.
fn crosses_separator(pattern: &[u8], part: core::ops::Range<usize>, shape: &Shape) -> bool {
    let mut at = part.start;
    while at < part.end {
        let (token, end) = crate::matcher::token_at(pattern, at, shape);
        match token {
            Token::Literal if pattern[at] == b'/' => return true,
            Token::Globstar => return true,
            // Go into it: its closer and the separators of its alternatives are literals here.
            Token::Group { first } => at = first,
            _ => at = end,
        }
    }
    false
}

/// A choice that a [`Way`] is inside of: one alternative of a group.
#[derive(Copy, Clone)]
struct Chosen {
    /// Index where the alternative ends, and the index after its group.
    end: u32,
    after_group: u32,
    /// Index in `ForkBuilder::chosen` of the choice around this one.
    outer: u32,
}

/// One way through the groups of a pattern, up to the end of a path segment.
struct Way {
    cursor: u32,
    /// The text of the segment so far.
    text: Vec<u8>,
    /// Index in `ForkBuilder::chosen` of the innermost choice that `cursor` is inside of.
    chosen: u32,
}

/// A component before it is known where it leads. Its text is in `ForkBuilder::text`, followed by a separator.
struct Node {
    start: u32,
    len: u32,
    /// The block after it, `NONE` if the pattern ends with it.
    next: u32,
}

/// The components that can match the path segment that starts at one index of the pattern.
struct Block {
    at: u32,
    chosen: u32,
    nodes: Vec<Node>,
    /// The pattern can end here, after a separator.
    ends_pattern: bool,
    /// Some node of it leads to the end of the pattern, so it gets components.
    has_components: bool,
    /// Index of its first component in the component vector, once it is there.
    placed: u32,
    /// A way from it goes into a group that repeats across separators, which is not for components.
    repeats: bool,
}

/// Makes the components for a pattern in which a group crosses a separator. The alternatives share what follows the group.
struct ForkBuilder<'p> {
    pattern: &'p [u8],
    shape: &'p Shape,
    from: u32,
    make_component: MakeComponent,
    /// The text of the components.
    text: Vec<u8>,
    blocks: Vec<Block>,
    /// The block that starts at each index of the pattern, `NONE` if none does yet.
    block_at: Vec<u32>,
    chosen: Vec<Chosen>,
    /// For each index of the pattern, the block whose scan was last there with no text. One way from there is enough.
    scanned_at: Vec<u32>,
    /// Bytes read and written so far. The build gives up at a multiple of the pattern's length.
    cost: usize,
    /// Where each absolute alternative goes on: after a drive (none for the root directory), at a block.
    absolute: Vec<(Vec<u8>, u32)>,
    /// Some block `repeats`.
    repeats: bool,
}

/// What a `ForkBuilder` knows of a pattern that is not for components: where its tails start.
pub(crate) struct GaveUp {
    /// For each absolute alternative: its drive (none for the root directory), the directory that its literal segments name, and the pattern after them.
    absolute: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>,
    /// Some alternative is a path below the cwd.
    has_relative_root: bool,
}

/// The components that a `ForkBuilder` made.
pub(crate) struct Built {
    /// The text of the components, which goes after the pattern.
    text: Vec<u8>,
    /// For each absolute alternative: its drive (none for the root directory) and its first component.
    absolute: Vec<(Vec<u8>, u32)>,
    /// Some alternative is a path below the cwd.
    has_relative_root: bool,
}

/// Returns true if `segment`, the first of a path, makes the path absolute: it is empty, or a drive on Windows.
fn starts_absolute_path(segment: &[u8]) -> bool {
    match segment {
        [] => true,
        [drive, b':'] => cfg!(windows) && drive.is_ascii_alphabetic(),
        _ => false,
    }
}

const NONE: u32 = u32::MAX;

/// For an index of the pattern, of the text or of a vector: `ForkPlan::of` and the budget keep them small.
pub(crate) fn as_u32(index: usize) -> u32 {
    u32::try_from(index).expect("int cast")
}

impl<'p> ForkBuilder<'p> {
    fn new(plan: &'p ForkPlan, make_component: MakeComponent) -> ForkBuilder<'p> {
        ForkBuilder {
            pattern: &plan.pattern,
            shape: &plan.shape,
            from: plan.from,
            make_component,
            text: Vec::new(),
            blocks: Vec::new(),
            block_at: vec![NONE; plan.pattern.len() + 1],
            chosen: Vec::new(),
            scanned_at: vec![NONE; plan.pattern.len() + 1],
            cost: 0,
            absolute: Vec::new(),
            repeats: false,
        }
    }

    /// Appends the components to `components`, if the pattern is for components.
    fn build(mut self, components: &mut Vec<Component>) -> Result<Built, GaveUp> {
        let budget = (self.pattern.len() * 64 + (1 << 16)).min(1 << 30);
        let root = self.block_for(self.from, NONE);
        // Scanning a block adds the blocks that its components lead to.
        let mut scanned = 0;
        while scanned < self.blocks.len() {
            self.scan(as_u32(scanned));
            scanned += 1;
            if self.cost > budget {
                return Err(self.gave_up(root, scanned));
            }
        }
        if self.repeats {
            return Err(self.gave_up(root, scanned));
        }
        // A block leads only to blocks further into the pattern, so those are known first.
        for at in (0..self.block_at.len()).rev() {
            let block = self.block_at[at];
            if block != NONE {
                let nodes = &self.blocks[block as usize].nodes;
                let has_components = nodes.iter().any(|node| self.leads_somewhere(node));
                self.blocks[block as usize].has_components = has_components;
            }
        }
        let (has_components, ends_pattern) = {
            let root = &self.blocks[root as usize];
            (root.has_components, root.ends_pattern)
        };
        if ends_pattern && let Some(before) = components.last().copied() {
            // A walk of an absolute pattern starts after its literal components, so it would not see the new one.
            if bun_paths::is_absolute(self.pattern) {
                return Err(self.gave_up(root, scanned));
            }
            // The component before the fork can end the pattern too: with the separator after it, as an alternative.
            let end = before.start + before.len + 1;
            let ending = (self.make_component)(&self.pattern[..end as usize], before.start, end);
            let Some(ending) = ending else {
                return Err(self.gave_up(root, scanned));
            };
            let index = components.len();
            if has_components {
                components[index - 1].alternative_follows = true;
                components[index - 1].next = as_u32(index + 1);
                components.push(ending);
            } else {
                components[index - 1] = ending;
            }
        } else if !has_components {
            components.clear();
        }
        if has_components {
            self.place(root, components);
        }
        let has_relative_root = !components.is_empty();
        let mut absolute = Vec::new();
        for (drive, block) in core::mem::take(&mut self.absolute) {
            if self.blocks[block as usize].has_components {
                absolute.push((drive, self.place(block, components)));
            }
        }
        Ok(Built {
            text: self.text,
            absolute,
            has_relative_root,
        })
    }

    /// For a pattern that is not for components: where its tails start. Only the first `scanned` blocks are known.
    fn gave_up(&self, root: u32, scanned: usize) -> GaveUp {
        let mut absolute = Vec::new();
        for (drive, block) in &self.absolute {
            // The tail of an absolute alternative starts in the directory that its literal segments name.
            let mut dir: Vec<u8> = Vec::new();
            let mut block = *block as usize;
            while block < scanned {
                let it = &self.blocks[block];
                let [node] = &it.nodes[..] else { break };
                let end = node.start + node.len;
                let segment = (self.make_component)(&self.text[..end as usize], node.start, end);
                let is_literal = segment.is_some_and(|it| it.syntax_hint == SyntaxHint::Literal);
                if it.repeats || it.ends_pattern || node.next == NONE || !is_literal {
                    break;
                }
                if !dir.is_empty() {
                    dir.push(bun_paths::SEP);
                }
                dir.extend_from_slice(&self.text[node.start as usize..end as usize]);
                block = node.next as usize;
            }
            // What is left of each alternative that the block is in, then what follows its group.
            let mut rest: Vec<u8> = Vec::new();
            let (mut at, mut chosen) = (self.blocks[block].at, self.blocks[block].chosen);
            while let Some(it) = self.chosen.get(chosen as usize) {
                rest.extend_from_slice(&self.pattern[at as usize..it.end as usize]);
                (at, chosen) = (it.after_group, it.outer);
            }
            rest.extend_from_slice(&self.pattern[at as usize..]);
            let tail = (drive.clone(), dir, rest);
            // With nothing left, only the directory itself can match, and a walk lists entries.
            if !tail.2.is_empty() && !absolute.contains(&tail) {
                absolute.push(tail);
            }
        }
        let root = &self.blocks[root as usize];
        GaveUp {
            absolute,
            has_relative_root: self.from != 0 || root.repeats || !root.nodes.is_empty(),
        }
    }

    /// Moves over the ends of alternatives and over separators: the index where the next segment starts.
    fn next_segment(&self, mut at: u32, mut chosen: u32) -> (u32, u32) {
        loop {
            if chosen != NONE && at == self.chosen[chosen as usize].end {
                at = self.chosen[chosen as usize].after_group;
                chosen = self.chosen[chosen as usize].outer;
            } else if self.pattern.get(at as usize) == Some(&b'/') {
                at += 1;
            } else {
                return (at, chosen);
            }
        }
    }

    /// The block for the segment that starts at `at`, or after the separators and ends of alternatives there.
    fn block_for(&mut self, at: u32, chosen: u32) -> u32 {
        let (at, chosen) = self.next_segment(at, chosen);
        if self.block_at[at as usize] == NONE {
            self.block_at[at as usize] = as_u32(self.blocks.len());
            self.blocks.push(Block {
                at,
                chosen,
                nodes: Vec::new(),
                ends_pattern: false,
                has_components: false,
                placed: NONE,
                repeats: false,
            });
        }
        self.block_at[at as usize]
    }

    /// Returns true if a separator or the end of the pattern follows `at`, so that a segment ends there.
    fn ends_segment(&self, mut at: u32, mut chosen: u32) -> bool {
        while chosen != NONE && at == self.chosen[chosen as usize].end {
            at = self.chosen[chosen as usize].after_group;
            chosen = self.chosen[chosen as usize].outer;
        }
        matches!(self.pattern.get(at as usize), None | Some(b'/'))
    }

    /// Finds the first component on every way from `block`.
    fn scan(&mut self, block: u32) {
        let pattern = self.pattern;
        let is_first_segment = self.from == 0 && self.blocks[block as usize].at == 0;
        let mut ways = vec![Way {
            cursor: self.blocks[block as usize].at,
            text: Vec::new(),
            chosen: self.blocks[block as usize].chosen,
        }];
        'ways: while let Some(mut way) = ways.pop() {
            loop {
                // At the end of an alternative the pattern goes on after its group.
                while way.chosen != NONE && way.cursor == self.chosen[way.chosen as usize].end {
                    way.cursor = self.chosen[way.chosen as usize].after_group;
                    way.chosen = self.chosen[way.chosen as usize].outer;
                }
                if way.text.is_empty() {
                    if self.scanned_at[way.cursor as usize] == block {
                        continue 'ways;
                    }
                    self.scanned_at[way.cursor as usize] = block;
                }
                let Some(&c) = pattern.get(way.cursor as usize) else {
                    if way.text.is_empty() {
                        self.blocks[block as usize].ends_pattern = true;
                    } else {
                        let node = self.node(&way.text, NONE);
                        self.blocks[block as usize].nodes.push(node);
                    }
                    continue 'ways;
                };
                if c == b'/' {
                    // An absolute path is not below the cwd: it is a walk of its own.
                    if is_first_segment && starts_absolute_path(&way.text) {
                        let next = self.block_for(way.cursor + 1, way.chosen);
                        let root = (way.text, next);
                        if !self.absolute.contains(&root) {
                            self.absolute.push(root);
                        }
                        continue 'ways;
                    }
                    if !way.text.is_empty() {
                        let next = self.block_for(way.cursor + 1, way.chosen);
                        let node = self.node(&way.text, next);
                        self.blocks[block as usize].nodes.push(node);
                        continue 'ways;
                    }
                    way.cursor += 1;
                    continue;
                }

                let at = way.cursor as usize;
                let (token, end) = crate::matcher::token_at(pattern, at, self.shape);
                self.cost += end - at;
                let Token::Group { first } = token else {
                    way.text.extend_from_slice(&pattern[at..end]);
                    way.cursor = as_u32(end);
                    continue;
                };
                let kind = GroupKind::at(pattern, at);
                let shape = self.shape;
                self.cost += 2 * (end - at);
                if kind == GroupKind::Not
                    || shape.is_sequence_at(first)
                    || !crosses_separator(pattern, first..end - 1, shape)
                {
                    // It matches within one segment: the matcher reads it.
                    way.text.extend_from_slice(&pattern[at..end]);
                    way.cursor = as_u32(end);
                    continue;
                }
                if kind == GroupKind::Repeated {
                    self.blocks[block as usize].repeats = true;
                    self.repeats = true;
                    continue 'ways;
                }

                let alternatives: Vec<(core::ops::Range<usize>, bool)> = (shape
                    .alternatives_at(first))
                .map(|part| (part.clone(), crosses_separator(pattern, part, shape)))
                .collect();
                let within_segment = alternatives.iter().filter(|it| !it.1).count();
                // In a group that is a whole segment, `.`, `..`, `**` and a plain name each get their own rules.
                let is_whole_segment =
                    way.text.is_empty() && self.ends_segment(as_u32(end), way.chosen);
                // So does an alternative that starts the segment with a `.`: a component names a `.` with its first byte.
                let names_dot = way.text.is_empty()
                    && (alternatives.iter())
                        .any(|(part, crosses)| !crosses && pattern[part.clone()].starts_with(b"."));
                let splits_all = is_whole_segment || within_segment == 1 || names_dot;
                let mut kept: Vec<u8> = Vec::new();
                for (part, crosses) in alternatives {
                    if splits_all || crosses {
                        self.cost += way.text.len() + 1;
                        self.chosen.push(Chosen {
                            end: as_u32(part.end),
                            after_group: as_u32(end),
                            outer: way.chosen,
                        });
                        ways.push(Way {
                            cursor: as_u32(part.start),
                            text: way.text.clone(),
                            chosen: as_u32(self.chosen.len() - 1),
                        });
                    } else {
                        kept.extend_from_slice(match (kept.is_empty(), pattern[at]) {
                            (true, b'{') => b"{",
                            (true, _) => b"@(",
                            (false, b'{') => b",",
                            (false, _) => b"|",
                        });
                        kept.extend_from_slice(&pattern[part]);
                    }
                }
                if kind == GroupKind::Optional {
                    self.cost += way.text.len() + 1;
                    ways.push(Way {
                        cursor: as_u32(end),
                        text: way.text.clone(),
                        chosen: way.chosen,
                    });
                }
                if kept.is_empty() {
                    continue 'ways;
                }
                kept.push(if pattern[at] == b'{' { b'}' } else { b')' });
                way.text.extend_from_slice(&kept);
                way.cursor = as_u32(end);
            }
        }
    }

    fn node(&mut self, text: &[u8], next: u32) -> Node {
        let start = self.text.len();
        push_without_negation(&mut self.text, text);
        let len = self.text.len() - start;
        self.text.push(b'/');
        self.cost += len + 1;
        Node {
            start: as_u32(start),
            len: as_u32(len),
            next,
        }
    }

    /// Returns true if the pattern can end with `node` or after it.
    fn leads_somewhere(&self, node: &Node) -> bool {
        (self.blocks.get(node.next as usize))
            .is_none_or(|next| next.has_components || next.ends_pattern)
    }

    fn component(&self, node: &Node, trailing_separator: bool) -> Component {
        let end = node.start + node.len + u32::from(trailing_separator);
        // `make_component` reads on to the end of its buffer for the `*.ext` fast path.
        let mut component = (self.make_component)(&self.text[..end as usize], node.start, end)
            .expect("a node has text");
        component.start += as_u32(self.pattern.len());
        component
    }

    /// Appends `root` and the blocks that it leads to, each as adjacent components, and links them. Returns the index of the first component of `root`.
    fn place(&mut self, root: u32, components: &mut Vec<Component>) -> u32 {
        // The index of a component, and the block that it leads to.
        let mut links: Vec<(u32, u32)> = Vec::new();
        let first = self.place_block(root, components, &mut links);
        let mut linked = 0;
        while linked < links.len() {
            let (component, block) = links[linked];
            linked += 1;
            components[component as usize].next = self.place_block(block, components, &mut links);
        }
        first
    }

    fn place_block(
        &mut self,
        block: u32,
        components: &mut Vec<Component>,
        links: &mut Vec<(u32, u32)>,
    ) -> u32 {
        if self.blocks[block as usize].placed != NONE {
            return self.blocks[block as usize].placed;
        }
        let first = as_u32(components.len());
        let nodes = core::mem::take(&mut self.blocks[block as usize].nodes);
        for node in &nodes {
            let Some(next) = self.blocks.get(node.next as usize) else {
                components.push(self.component(node, false));
                continue;
            };
            // One component goes on to the next block. One more ends the pattern, if a separator can.
            let (has_components, ends_pattern) = (next.has_components, next.ends_pattern);
            if has_components {
                links.push((as_u32(components.len()), node.next));
                components.push(self.component(node, false));
            }
            if ends_pattern {
                components.push(self.component(node, true));
            }
        }
        let count = components.len() - first as usize;
        for component in &mut components[first as usize..][..count.saturating_sub(1)] {
            component.alternative_follows = true;
        }
        self.blocks[block as usize].placed = first;
        first
    }
}

/// What a walk has apart from the components below the cwd. Only a pattern in which a group crosses a separator has it.
pub(crate) struct Roots {
    /// One for each `SyntaxHint::Tail` component. Those are the last components.
    pub(crate) tails: Vec<Tail>,
    /// The absolute alternatives of a group that starts the pattern, as in `{/a/*,b/*}`. Each is a walk from its own directory.
    pub(crate) absolute: Vec<AbsoluteRoot>,
    /// False if every alternative of a group that starts the pattern is absolute. Then nothing is below the cwd.
    pub(crate) has_relative: bool,
}

impl Roots {
    /// Takes what `Forks::build` made. The text of its components goes after `pattern`, and each tail gets a component.
    #[cold]
    pub(crate) fn of(
        forked: Forked,
        pattern: &mut Box<[u8]>,
        components: &mut Vec<Component>,
        cwd: &[u8],
    ) -> Roots {
        let mut roots = Roots {
            tails: Vec::new(),
            absolute: Vec::new(),
            has_relative: true,
        };
        match forked {
            Forked::Components(built) => {
                *pattern = [&pattern[..], &built.text[..]].concat().into_boxed_slice();
                roots.has_relative = built.has_relative_root;
                for (drive, first) in &built.absolute {
                    // The walk starts in the directory that the literal components name.
                    let mut path = root_of(cwd, drive);
                    let root_len = path.len();
                    let mut first = *first;
                    loop {
                        let component = &components[first as usize];
                        // The last component stays: the walk matches an entry with it.
                        if component.alternative_follows
                            || component.is_last()
                            || component.syntax_hint != SyntaxHint::Literal
                        {
                            break;
                        }
                        path.extend_from_slice(component.pattern_slice(pattern));
                        path.push(bun_paths::SEP);
                        first = component.next;
                    }
                    // Only the root directory ends with a separator.
                    if path.len() > root_len {
                        path.pop();
                    }
                    // Alternatives that start in one directory are one walk of it.
                    match (roots.absolute.iter_mut()).find(|root| *root.path == *path) {
                        Some(root) => root.first.push(first),
                        None => roots.absolute.push(AbsoluteRoot {
                            path: path.into_boxed_slice(),
                            first: vec![first],
                        }),
                    }
                }
            }
            Forked::Tail(plan, gave_up) => {
                let component = components[components.len() - 1];
                let start = component.start as usize;
                let index = as_u32(components.len() - 1);
                roots
                    .tails
                    .push(Tail::new(&plan.pattern[start..], start != 0, index));
                roots.has_relative = gave_up.has_relative_root;
                // An absolute alternative has a tail of its own: what is left of that alternative, below its directory.
                for (drive, dir, rest) in &gave_up.absolute {
                    let index = as_u32(components.len());
                    components.push(component);
                    roots.tails.push(Tail::new(rest, true, index));
                    roots.absolute.push(AbsoluteRoot {
                        path: [&root_of(cwd, drive)[..], &dir[..]]
                            .concat()
                            .into_boxed_slice(),
                        first: vec![index],
                    });
                }
            }
        }
        roots
    }
}

/// The root directory, which on Windows is the one of the drive of `cwd`.
pub(crate) fn filesystem_root(cwd: &[u8]) -> &[u8] {
    if IS_WINDOWS {
        bun_paths::resolve_path::windows_filesystem_root(cwd)
    } else {
        b"/"
    }
}

/// The root directory of `drive`, or of `cwd` if there is none.
fn root_of(cwd: &[u8], drive: &[u8]) -> Vec<u8> {
    if drive.is_empty() {
        filesystem_root(cwd).to_vec()
    } else {
        [drive, &[bun_paths::SEP]].concat()
    }
}

/// Where the walks of absolute alternatives start.
pub(crate) struct AbsoluteRoot {
    pub(crate) path: Box<[u8]>,
    /// For each alternative that starts here: the first component to match below `path`.
    pub(crate) first: Vec<u32>,
}
