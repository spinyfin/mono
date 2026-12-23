//! Static reading of a cell script that makes several tool calls: which
//! calls it makes, and which call's result each `text()` block prints.
//!
//! The grammar is deliberately closed — declarations bound to awaited calls,
//! `text(…)`, and `for…of` / `forEach` over an array of results. Any other
//! statement (conditionals, functions, `load`, a call inside an expression)
//! yields no plan, because the block order could then not be trusted.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Reading, Status, result_status};
use crate::cell::{balanced_object_literal, js_call_sites, literal_command, object_literal_string_field};

const POLL_CALL: &str = "write_stdin";
const CALLS: &[&str] = &["exec_command", "shell", POLL_CALL];

/// One tool call the script makes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlannedCall {
    /// Starts a command; `None` when its text is not a literal.
    Exec { command: Option<String> },
    /// Polls a session; `None` when the id is not a literal.
    Poll { session_id: Option<String> },
}

/// Which call's result, in which wrapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Slot {
    Result(usize),
    /// A `Promise.allSettled` element: `{status, value | reason}`.
    Settled(usize),
}

/// What one `text()` block holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Print {
    One(Slot),
    Array(Vec<Slot>),
    /// Anything that is not a whole result — a literal, a projected field
    /// such as raw `output`. Never read, whatever it looks like.
    Opaque,
}

/// The calls a script makes and the blocks it prints, both in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellPlan {
    pub calls: Vec<PlannedCall>,
    prints: Vec<Print>,
}

impl CellPlan {
    /// Whether every call starts a command. A plan is otherwise all polls.
    pub fn issues_commands(&self) -> bool {
        matches!(self.calls.first(), Some(PlannedCall::Exec { .. }))
    }

    /// Attribute printed blocks to calls. Empty unless there is exactly one
    /// block per `text()` call the script makes.
    pub fn readings(&self, blocks: &[String]) -> Vec<Reading> {
        let mut readings = Vec::new();
        if blocks.len() != self.prints.len() {
            return readings;
        }
        for (print, block) in self.prints.iter().zip(blocks) {
            let Ok(value) = serde_json::from_str::<Value>(block) else {
                continue;
            };
            match print {
                Print::One(slot) => readings.extend(self.read(*slot, &value)),
                Print::Array(slots) => {
                    if let Some(items) = value.as_array().filter(|items| items.len() == slots.len()) {
                        readings.extend(
                            slots
                                .iter()
                                .zip(items)
                                .filter_map(|(slot, item)| self.read(*slot, item)),
                        );
                    }
                }
                Print::Opaque => {}
            }
        }
        readings
    }

    fn read(&self, slot: Slot, value: &Value) -> Option<Reading> {
        let (call, value) = match slot {
            Slot::Result(call) => (call, value),
            Slot::Settled(call) => {
                if value.get("status").and_then(Value::as_str) != Some("fulfilled") {
                    return None;
                }
                (call, value.get("value")?)
            }
        };
        let (mut session_id, status): (Option<String>, Status) = result_status(value)?;
        if let Some(PlannedCall::Poll {
            session_id: Some(planned),
        }) = self.calls.get(call)
        {
            if session_id.as_ref().is_some_and(|seen| seen != planned) {
                return None;
            }
            session_id = Some(planned.clone());
        }
        Some(Reading {
            call,
            session_id,
            status,
        })
    }
}

/// The plan for a script that starts two or more commands, or that only
/// polls sessions. `None` for every other script.
pub fn plan_cell_script(source: &str) -> Option<CellPlan> {
    let sites = js_call_sites(source, CALLS).len();
    if sites == 0 {
        return None;
    }
    let mut parser = Parser {
        source,
        tokens: tokenize(source)?,
        at: 0,
        plan: CellPlan {
            calls: Vec::new(),
            prints: Vec::new(),
        },
        bindings: HashMap::new(),
    };
    while parser.at < parser.tokens.len() {
        parser.statement()?;
    }
    // A call the grammar skipped over would leave the plan incomplete.
    if parser.plan.calls.len() != sites {
        return None;
    }
    let execs = parser
        .plan
        .calls
        .iter()
        .filter(|call| matches!(call, PlannedCall::Exec { .. }))
        .count();
    let supported = (execs == sites && sites >= 2) || execs == 0;
    supported.then_some(parser.plan)
}

/// Whether a cell script has two or more command-starting call sites
/// (`exec_command` / `shell`), or mixes a command-starting call with a
/// `write_stdin` call targeting a literal session id (potentially a different
/// session from the command it started).
///
/// Single-command wrappers that poll `r.session_id` on the one command they
/// started return `false`, keeping their existing single-result handling
/// unchanged.
pub fn has_multiple_command_calls(source: &str) -> bool {
    let exec_sites = js_call_sites(source, crate::cell::COMMAND_BEARING_CELL_CALLS).len();
    if exec_sites >= 2 {
        return true;
    }
    exec_sites == 1 && !crate::cell::write_stdin_session_ids_from_script(source).is_empty()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    /// String, template or number.
    Literal,
    Punct(u8),
}

#[derive(Clone, Copy)]
struct Token {
    kind: Kind,
    start: usize,
    end: usize,
}

/// Tokenise, treating each string and template as one literal. `None` for
/// anything this cannot lex reliably, including a bare `/` (regex or
/// division) and an unterminated literal or comment.
fn tokenize(source: &str) -> Option<Vec<Token>> {
    let bytes = source.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || !b.is_ascii();
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        let start = at;
        let kind = if byte.is_ascii_whitespace() {
            at += 1;
            continue;
        } else if byte == b'/' {
            match bytes.get(at + 1) {
                Some(b'/') => at += source[at..].find('\n').unwrap_or(source.len() - at),
                Some(b'*') => at += 2 + source[at + 2..].find("*/")? + 2,
                _ => return None,
            }
            continue;
        } else if matches!(byte, b'"' | b'\'' | b'`') {
            at = skip_quoted(bytes, at)?;
            Kind::Literal
        } else if is_word(byte) {
            while at < bytes.len() && is_word(bytes[at]) {
                at += 1;
            }
            if byte.is_ascii_digit() {
                Kind::Literal
            } else {
                Kind::Word
            }
        } else {
            at += 1;
            Kind::Punct(byte)
        };
        tokens.push(Token { kind, start, end: at });
    }
    Some(tokens)
}

/// The offset just past the string or template opening at `at`.
fn skip_quoted(bytes: &[u8], mut at: usize) -> Option<usize> {
    let quote = bytes[at];
    at += 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b if b == quote => return Some(at + 1),
            b'$' if quote == b'`' && bytes.get(at + 1) == Some(&b'{') => {
                let mut depth = 0usize;
                at += 1;
                loop {
                    match *bytes.get(at)? {
                        b'"' | b'\'' | b'`' => {
                            at = skip_quoted(bytes, at)?;
                            continue;
                        }
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        _ => {}
                    }
                    at += 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            _ => at += 1,
        }
    }
    None
}

#[derive(Clone)]
enum Binding {
    One(Slot),
    Many(Vec<Slot>),
}

impl From<Binding> for Print {
    fn from(binding: Binding) -> Self {
        match binding {
            Binding::One(slot) => Print::One(slot),
            Binding::Many(slots) => Print::Array(slots),
        }
    }
}

struct Parser<'a> {
    source: &'a str,
    tokens: Vec<Token>,
    at: usize,
    /// The calls and prints read so far.
    plan: CellPlan,
    bindings: HashMap<&'a str, Binding>,
}

impl<'a> Parser<'a> {
    fn peek(&self, punct: u8) -> bool {
        self.tokens
            .get(self.at)
            .is_some_and(|token| token.kind == Kind::Punct(punct))
    }

    fn eat(&mut self, punct: u8) -> bool {
        let found = self.peek(punct);
        self.at += usize::from(found);
        found
    }

    fn expect(&mut self, punct: u8) -> Option<()> {
        self.eat(punct).then_some(())
    }

    fn text(&self, token: Token) -> &'a str {
        &self.source[token.start..token.end]
    }

    fn word(&mut self) -> Option<&'a str> {
        let token = *self.tokens.get(self.at).filter(|token| token.kind == Kind::Word)?;
        self.at += 1;
        Some(self.text(token))
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let found = self
            .tokens
            .get(self.at)
            .is_some_and(|token| token.kind == Kind::Word && self.text(*token) == word);
        self.at += usize::from(found);
        found
    }

    fn eat_declaration(&mut self) -> bool {
        self.eat_word("const") || self.eat_word("let") || self.eat_word("var")
    }

    /// Consume up to, not including, the first unmatched closing bracket.
    fn skip_to_close(&mut self) -> Option<()> {
        let mut depth = 0usize;
        loop {
            match self.tokens.get(self.at)?.kind {
                Kind::Punct(b'(' | b'[' | b'{') => depth += 1,
                Kind::Punct(b')' | b']' | b'}') if depth == 0 => return Some(()),
                Kind::Punct(b')' | b']' | b'}') => depth -= 1,
                _ => {}
            }
            self.at += 1;
        }
    }

    fn statement(&mut self) -> Option<()> {
        if self.eat(b';') {
            return Some(());
        }
        if self.eat_declaration() {
            self.declaration()?;
        } else if self.eat_word("await") {
            self.awaited()?;
        } else if self.eat_word("text") {
            self.print()?;
        } else if self.eat_word("for") {
            self.for_of()?;
        } else {
            self.for_each()?;
        }
        self.eat(b';');
        Some(())
    }

    fn declaration(&mut self) -> Option<()> {
        if self.eat(b'[') {
            let mut names = Vec::new();
            while !self.eat(b']') {
                names.push(self.word()?);
                self.eat(b',');
            }
            self.expect(b'=')?;
            self.eat_word("await").then_some(())?;
            let Binding::Many(slots) = self.awaited()? else {
                return None;
            };
            if names.len() > slots.len() {
                return None;
            }
            for (name, slot) in names.into_iter().zip(slots) {
                self.bindings.insert(name, Binding::One(slot));
            }
            return Some(());
        }
        let name = self.word()?;
        self.expect(b'=')?;
        if self.eat_word("await") {
            let binding = self.awaited()?;
            self.bindings.insert(name, binding);
            return Some(());
        }
        // A constant: a literal, or an object or array literal.
        self.bindings.remove(name);
        if self.eat(b'{') || self.eat(b'[') {
            self.skip_to_close()?;
            self.at += 1;
        } else {
            self.tokens.get(self.at).filter(|token| token.kind == Kind::Literal)?;
            self.at += 1;
        }
        Some(())
    }

    /// The expression after `await`: one call, or `Promise.all[Settled]` of
    /// a literal array of calls.
    fn awaited(&mut self) -> Option<Binding> {
        if !self.eat_word("Promise") {
            return Some(Binding::One(Slot::Result(self.call()?)));
        }
        self.expect(b'.')?;
        let wrap = match self.word()? {
            "all" => Slot::Result,
            "allSettled" => Slot::Settled,
            _ => return None,
        };
        self.expect(b'(')?;
        self.expect(b'[')?;
        let mut slots = Vec::new();
        while !self.eat(b']') {
            slots.push(wrap(self.call()?));
            if !self.eat(b',') {
                self.expect(b']')?;
                break;
            }
        }
        self.expect(b')')?;
        Some(Binding::Many(slots))
    }

    fn call(&mut self) -> Option<usize> {
        if self.eat_word("tools") {
            self.expect(b'.')?;
        }
        let name = self.word().filter(|name| CALLS.contains(name))?;
        let open = *self.tokens.get(self.at)?;
        self.expect(b'(')?;
        self.skip_to_close()?;
        let close = *self.tokens.get(self.at)?;
        self.expect(b')')?;
        let args = &self.source[open.end..close.start];
        self.plan.calls.push(if name == POLL_CALL {
            PlannedCall::Poll {
                session_id: balanced_object_literal(args)
                    .and_then(|object| object_literal_string_field(object, "session_id")),
            }
        } else {
            PlannedCall::Exec {
                command: literal_command(args),
            }
        });
        Some(self.plan.calls.len() - 1)
    }

    /// `text(…)`: one block, whatever the argument is.
    fn print(&mut self) -> Option<()> {
        self.expect(b'(')?;
        let start = self.at;
        let print = match self.whole_result().filter(|_| self.peek(b')')) {
            Some(print) => print,
            None => {
                self.at = start;
                self.skip_to_close()?;
                Print::Opaque
            }
        };
        self.plan.prints.push(print);
        self.expect(b')')
    }

    /// An argument that prints results unaltered, optionally through
    /// `JSON.stringify`.
    fn whole_result(&mut self) -> Option<Print> {
        if !self.eat_word("JSON") {
            return self.value();
        }
        self.expect(b'.')?;
        self.eat_word("stringify").then_some(())?;
        self.expect(b'(')?;
        let print = self.value()?;
        // A replacer could rewrite the result, so only `null` is accepted;
        // the indent that may follow it cannot.
        if self.eat(b',') {
            self.eat_word("null").then_some(())?;
            if self.eat(b',') {
                self.skip_to_close()?;
            }
        }
        self.expect(b')')?;
        Some(print)
    }

    fn value(&mut self) -> Option<Print> {
        if self.eat_word("await") {
            return Some(self.awaited()?.into());
        }
        let name = self.word()?;
        let mut binding = self.bindings.get(name)?.clone();
        if self.eat(b'[') {
            let Binding::Many(slots) = binding else {
                return None;
            };
            let token = *self.tokens.get(self.at)?;
            let index: usize = self.text(token).parse().ok()?;
            self.at += 1;
            self.expect(b']')?;
            binding = Binding::One(*slots.get(index)?);
        }
        if self.eat(b'.') {
            // Only unwrapping a settled element keeps the whole result.
            let Binding::One(Slot::Settled(call)) = binding else {
                return None;
            };
            self.eat_word("value").then_some(())?;
            binding = Binding::One(Slot::Result(call));
        }
        Some(binding.into())
    }

    fn for_of(&mut self) -> Option<()> {
        self.expect(b'(')?;
        self.eat_declaration().then_some(())?;
        let item = self.word()?;
        self.eat_word("of").then_some(())?;
        let array = self.word()?;
        self.expect(b')')?;
        self.each(array, item)
    }

    /// `results.forEach(text)` or `results.forEach(r => …)`.
    fn for_each(&mut self) -> Option<()> {
        let array = self.word()?;
        self.expect(b'.')?;
        self.eat_word("forEach").then_some(())?;
        self.expect(b'(')?;
        if self.eat_word("text") {
            let Binding::Many(slots) = self.bindings.get(array)? else {
                return None;
            };
            self.plan.prints.extend(slots.clone().into_iter().map(Print::One));
        } else {
            let parenthesised = self.eat(b'(');
            let item = self.word()?;
            if parenthesised {
                if self.eat(b',') {
                    self.word()?;
                }
                self.expect(b')')?;
            }
            self.expect(b'=')?;
            self.expect(b'>')?;
            self.each(array, item)?;
        }
        self.expect(b')')
    }

    /// Replay a loop body of `text()` calls once per array element.
    fn each(&mut self, array: &'a str, item: &'a str) -> Option<()> {
        let Binding::Many(slots) = self.bindings.get(array)?.clone() else {
            return None;
        };
        if slots.is_empty() {
            return None;
        }
        let shadowed = self.bindings.remove(item);
        let body = self.at;
        for slot in slots {
            self.at = body;
            self.bindings.insert(item, Binding::One(slot));
            if self.eat(b'{') {
                while !self.eat(b'}') {
                    self.eat_word("text").then_some(())?;
                    self.print()?;
                    self.eat(b';');
                }
            } else {
                self.eat_word("text").then_some(())?;
                self.print()?;
            }
        }
        self.bindings.remove(item);
        if let Some(binding) = shadowed {
            self.bindings.insert(item, binding);
        }
        Some(())
    }
}
