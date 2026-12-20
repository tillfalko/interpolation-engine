use crate::model::{FunctionDef, FunctionParam, NamedProc, Program, ProgramLoadContext, Task};
use anyhow::{Result, anyhow};
use serde_json::{json, Map, Number, Value};
use std::collections::HashMap;

pub fn load_program(ctx: &mut ProgramLoadContext) -> Result<Program> {
    // `save_states` is engine-generated, always the last top-level statement, and needs no parsing
    // or analysis to run the program — so read only the body up to it. This skips reading and
    // building Values for a serialized-state tail that can be hundreds of megabytes with blobs.
    let body = crate::save_states::read_body(&ctx.program_path)?;
    NewParser::new(&body).parse_program()
}

/// Reads one literal value written as program source: a save-state slot, an `--inserts-dir`
/// `.ie` file. It is read exactly as the same text after `x =` in a program would be
/// (`NewParser`), and must be a value alone: no call, block, interpolated call or spread, which
/// would need running. The inverse of `save::format_ie_value` / `format_ie_inline`.
pub fn parse_insert_value(raw: &str) -> Result<Value> {
    fn is_literal(value: &Value) -> bool {
        match value {
            Value::Array(items) => items.iter().all(is_literal),
            Value::Object(map) => map
                .iter()
                .all(|(k, v)| k != "__expr" && !k.starts_with(crate::common::SPREAD) && is_literal(v)),
            _ => true,
        }
    }
    let mut parser = NewParser::new(raw);
    parser.skip_ws_and_comments();
    let expr = parser.parse_expr(BareStop::Statement)?;
    parser.skip_ws_and_comments();
    if !parser.eof() {
        return Err(parser.error("Unexpected trailing input: a value here is one string, list or object"));
    }
    match expr {
        ParsedExpr::Value(value) if is_literal(&value) => Ok(value),
        _ => Err(anyhow!("line 1: expected a literal value (a string, list or object), not an expression")),
    }
}

pub fn parse_function_interpolation(raw: &str) -> Result<(String, Map<String, Value>)> {
    let mut parser = NewParser::new(raw);
    let ParsedExpr::Call {
        name,
        args,
        positional,
        line,
    } = parser.parse_call_expr()?
    else {
        unreachable!()
    };
    parser.skip_ws_and_comments();
    if !parser.eof() {
        return Err(parser.error("Unexpected trailing input in function interpolation"));
    }
    if !positional.is_empty() {
        return Err(anyhow!(
            "line {line}: function interpolations require keyword arguments"
        ));
    }
    Ok((name, args.into_iter().collect()))
}

struct NewParser<'a> {
    input: &'a str,
    pos: usize,
    line: i64,
    temp_counter: usize,
    named_procs: HashMap<String, NamedProc>,
    functions: HashMap<String, FunctionDef>,
    /// Inside a pattern, where `*`, `+`, `~`, `&`, `|` and `!` are operators.
    in_pattern: bool,
    /// What `return(…)` sets in each block being parsed, innermost last.
    returns: Vec<ReturnTo>,
    /// The `ReturnTo` the next block parsed takes; a block takes `ReturnTo::Nothing` by default.
    next_block_returns: Option<ReturnTo>,
}

/// What `return(v)` writes in a block.
#[derive(Clone)]
enum ReturnTo {
    /// A block whose value is unused.
    Nothing,
    /// A scoped proc, which writes the keys it names.
    ScopedProc,
    /// The key of `name = { … }`, or a function's `common::RETURN_KEY`.
    Key(String),
}

enum ParsedTop {
    Tasks(Vec<Task>),
    GenerationArgs(Map<String, Value>),
    SaveStates(Map<String, Value>),
}

enum ParsedExpr {
    Value(Value),
    Call {
        name: String,
        args: Vec<(String, Value)>,
        positional: Vec<Value>,
        line: i64,
    },
    Length {
        name: String,
        line: i64,
    },
    /// `{ … return(v) … }` as a value: the block, whose `return` writes `temp`.
    Block {
        task: Task,
        temp: String,
    },
    /// `subject @ rules` applies the first matching rule once; `@@` repeats until the value stops
    /// changing.
    Replacement {
        item: Box<ParsedExpr>,
        maps: Vec<Value>,
        repeat: bool,
        line: i64,
    },
}

impl<'a> NewParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            pos: 0,
            line: 1,
            temp_counter: 0,
            named_procs: HashMap::new(),
            functions: HashMap::new(),
            in_pattern: false,
            returns: Vec::new(),
            next_block_returns: None,
        }
    }

    fn parse_program(&mut self) -> Result<Program> {
        let mut order = Vec::new();
        let mut completion_args = Map::new();
        let mut save_states = Map::new();
        let mut saw_generation_args = false;
        let mut saw_save_states = false;

        while !self.at_end_after_ws()? {
            let start = self.pos;
            let line = self.line;
            let parsed = self.parse_top_statement();
            let top = self.attach_line(line, parsed)?;
            // `save_states` must be the final top-level statement (the runtime relies on this to load
            // only the program body). Anything after it is a program error.
            if saw_save_states {
                return Err(self.error("save_states must be the final statement in the program"));
            }
            match top {
                ParsedTop::Tasks(tasks) => order.extend(tasks),
                ParsedTop::GenerationArgs(args) => {
                    if saw_generation_args {
                        return Err(self.error("generation_args may only be called once"));
                    }
                    saw_generation_args = true;
                    completion_args = args;
                }
                ParsedTop::SaveStates(states) => {
                    save_states = states;
                    saw_save_states = true;
                }
            }
            self.skip_ws_and_comments();
            // A statement that parsed without advancing means the cursor is on a stray closer
            // (`}`/`)`) that nothing opened. Reject it rather than spin forever on the same token.
            self.guard_progress(start)?;
        }

        let mut default_state = Map::new();
        default_state.insert("order_index".to_string(), Value::Number(Number::from(1)));
        default_state.insert("inserts".to_string(), Value::Object(Map::new()));

        Ok(Program {
            default_state,
            order,
            named_procs: self.named_procs.clone(),
            functions: self.functions.clone(),
            save_states,
            completion_args,
        })
    }

    fn parse_top_statement(&mut self) -> Result<ParsedTop> {
        self.skip_ws_and_comments();
        if self.starts_call_named("generation_args") {
            let ParsedExpr::Call {
                args,
                positional,
                line,
                ..
            } = self.parse_call_expr()?
            else {
                unreachable!()
            };
            if !positional.is_empty() {
                return Err(anyhow!(
                    "line {line}: generation_args does not accept positional arguments"
                ));
            }
            return Ok(ParsedTop::GenerationArgs(args.into_iter().collect()));
        }
        if self.starts_call_named("save_states") {
            let ParsedExpr::Call {
                args,
                positional,
                line,
                ..
            } = self.parse_call_expr()?
            else {
                unreachable!()
            };
            if !positional.is_empty() {
                return Err(anyhow!(
                    "line {line}: save_states does not accept positional arguments"
                ));
            }
            return Ok(ParsedTop::SaveStates(args.into_iter().collect()));
        }
        Ok(ParsedTop::Tasks(vec![self.parse_parallel_statement()?]))
    }

    fn parse_statement_list(&mut self, stop: char) -> Result<Vec<Task>> {
        let returns = self.next_block_returns.take().unwrap_or(ReturnTo::Nothing);
        self.returns.push(returns);
        let tasks = self.parse_statement_list_inner(stop);
        self.returns.pop();
        tasks
    }

    fn parse_statement_list_inner(&mut self, stop: char) -> Result<Vec<Task>> {
        // The line the block opened on, so running off the end blames the unclosed opener rather
        // than the last line of the file.
        let open_line = self.line;
        let mut tasks = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(stop) {
                break;
            }
            if self.eof() {
                return Err(self.error(&format!(
                    "unclosed block from line {open_line}: expected '{stop}' to close it"
                )));
            }
            let start = self.pos;
            tasks.push(self.parse_parallel_statement()?);
            self.skip_ws_and_comments();
            // No progress here means a stray closer that doesn't match this list's `stop` (e.g. a
            // `)` inside a `{ ... }` block); error instead of looping on it forever.
            self.guard_progress(start)?;
        }
        Ok(tasks)
    }

    fn parse_parallel_statement(&mut self) -> Result<Task> {
        self.parse_parallel_with(&mut |parser| parser.parse_statement_unit())
    }

    /// `unit (& unit)*` and the other parallel operators, each unit read by `unit`.
    fn parse_parallel_with(&mut self, unit: &mut dyn FnMut(&mut Self) -> Result<Task>) -> Result<Task> {
        let mut left = unit(self)?;
        loop {
            self.skip_inline_ws_and_comments();
            let op_line = self.line;
            let Some(op) = self.consume_parallel_operator() else {
                break;
            };
            let mut tasks = vec![task_value(left), task_value(unit(self)?)];
            loop {
                self.skip_inline_ws_and_comments();
                let checkpoint = (self.pos, self.line);
                if self.consume_parallel_operator() == Some(op) {
                    // `&|`/`|&` name a racer and a waiter — roles that are only defined for two
                    // branches. Reject a third in the same run; nest with braces for more.
                    if is_one_sided(op) {
                        return Err(self.error(&format!(
                            "'{}' joins exactly two branches; group with braces for more",
                            operator_symbol(op)
                        )));
                    }
                    tasks.push(task_value(unit(self)?));
                } else {
                    self.pos = checkpoint.0;
                    self.line = checkpoint.1;
                    break;
                }
            }
            left = build_parallel_task(op, op_line, tasks);
        }
        Ok(left)
    }

    fn parse_statement_unit(&mut self) -> Result<Task> {
        // Backstop: every statement carries a source line, so any error produced while parsing one
        // gets that line attached unless it already names a (more precise, inner) line. This makes
        // a missing `line N:` impossible to leak from statement parsing, rather than relying on
        // each error site to remember the prefix.
        self.skip_ws_and_comments();
        let line = self.line;
        let result = self
            .parse_statement_unit_inner()
            .and_then(|task| self.lower_call_interps_in_task(task, line));
        self.attach_line(line, result)
    }

    fn is_function(&self, name: &str) -> bool {
        self.functions.contains_key(name)
    }

    /// Rewrites `{ f(...) }` interpolations in this statement's own values into prelude tasks: each
    /// call runs into a synthetic temp, and the interpolation is replaced with `{temp}`. The
    /// statement then runs after its preludes. A match case's patterns lower like any value; nested
    /// statement bodies (`tasks`, a case's branch) are left alone — they are parsed as their own
    /// units and lowered the same way before this runs — so a call only ever lifts to the statement
    /// that wrote it, never out of a match branch or proc body.
    fn lower_call_interps_in_task(&mut self, task: Task, line: i64) -> Result<Task> {
        // `serial`/`parallel` only group statements in the same scope, so recurse through their
        // sub-tasks (a synthesized wrapper — e.g. a match's `serial[__match]` — is otherwise opaque
        // to the value walk below). A `__proc`/`for` body and a match's `cases` are separate scopes
        // parsed as their own units, so their tasks are left alone — a call never lifts out of them.
        let cmd = task
            .get("cmd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let recurse_subtasks =
            matches!(
                cmd.as_str(),
                "proc" | "parallel_wait" | "parallel_race" | "parallel_one_sided"
            );
        let mut preludes = Vec::new();
        let mut rewritten = Map::new();
        for (key, value) in task {
            // A case's patterns interpolate in the enclosing scope, so their calls hoist like any
            // value; its branch is its own unit, lowered when it was parsed.
            if key == "cases" {
                let value = self.lower_match_case_patterns(value, line, &mut preludes)?;
                rewritten.insert(key, value);
                continue;
            }
            if key == "tasks" {
                let value = if recurse_subtasks {
                    self.lower_call_interps_in_subtasks(value, line)?
                } else {
                    value
                };
                rewritten.insert(key, value);
                continue;
            }
            if key == "maps" {
                let value = self.lower_replacement_maps(value, line, &mut preludes)?;
                rewritten.insert(key, value);
                continue;
            }
            let (mut p, value) = self.lower_call_interps_in_value(value, line)?;
            preludes.append(&mut p);
            rewritten.insert(key, value);
        }
        if preludes.is_empty() {
            return Ok(rewritten);
        }
        preludes.push(rewritten);
        Ok(lowered_proc_task(line, preludes))
    }

    fn lower_match_case_patterns(&mut self, cases: Value, line: i64, stmt_preludes: &mut Vec<Task>) -> Result<Value> {
        let Value::Array(cases) = cases else {
            return Ok(cases);
        };
        let mut out = Vec::with_capacity(cases.len());
        for case in cases {
            let Value::Object(mut case) = case else {
                out.push(case);
                continue;
            };
            if let Some(pattern) = case.remove("pattern") {
                let (mut p, pattern) = self.lower_call_interps_in_value(pattern, line)?;
                stmt_preludes.append(&mut p);
                case.insert("pattern".to_string(), pattern);
            }
            out.push(Value::Object(case));
        }
        Ok(Value::Array(out))
    }

    /// An embedded call in a rule's value (`@( * : [f(x = {1})] )`) as one of the rule's per-match
    /// preludes, run into a temp the value then reads: the call needs the match's captures.
    fn lower_embedded_in_rule_value(&mut self, value: Value, line: i64, preludes: &mut Vec<Task>) -> Result<Value> {
        Ok(match value {
            Value::Object(mut obj) if obj.get("__expr").and_then(Value::as_bool) == Some(true) => {
                obj.remove("__expr");
                // A block writes its own key with `return(…)`.
                if let Some(key) = obj.get("returns").and_then(Value::as_str).map(str::to_string) {
                    preludes.push(obj);
                    return Ok(insert_ref_value(&key));
                }
                let cmd = obj.get("cmd").and_then(Value::as_str).unwrap_or("expr").to_string();
                let temp = self.synthetic_temp(&format!("rule_{cmd}"));
                // Its own arguments lower as a statement's would, their preludes running first.
                let (mut own, task) = self.lower_call_interps_in_value(Value::Object(obj), line)?;
                let Value::Object(mut task) = task else { unreachable!("an object lowers to an object") };
                task.insert("output_name".to_string(), Value::String(temp.clone()));
                preludes.append(&mut own);
                preludes.push(task);
                insert_ref_value(&temp)
            }
            Value::Object(obj) => Value::Object(
                obj.into_iter()
                    .map(|(k, v)| Ok((k, self.lower_embedded_in_rule_value(v, line, preludes)?)))
                    .collect::<Result<_>>()?,
            ),
            Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .map(|v| self.lower_embedded_in_rule_value(v, line, preludes))
                    .collect::<Result<_>>()?,
            ),
            other => other,
        })
    }

    /// Lowers call interpolations in a replace's `maps`. A map's `pattern` interpolates once in the
    /// enclosing scope, so its calls hoist to `stmt_preludes` like any value. A map's `value`
    /// interpolates *per match*, with the pattern's captures (`{1}`, `{2}`, …) bound — so its calls
    /// must run per match and cannot be lifted out (the captures don't exist there). They lower into
    /// the entry's own `preludes`, which the runtime runs per match with the captures in scope.
    fn lower_replacement_maps(
        &mut self,
        maps: Value,
        line: i64,
        stmt_preludes: &mut Vec<Task>,
    ) -> Result<Value> {
        let Value::Array(entries) = maps else {
            return Ok(maps);
        };
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let Value::Object(mut map) = entry else {
                out.push(entry);
                continue;
            };
            if let Some(pattern) = map.remove("pattern") {
                let (mut p, pattern) = self.lower_call_interps_in_value(pattern, line)?;
                stmt_preludes.append(&mut p);
                map.insert("pattern".to_string(), pattern);
            }
            if let Some(value) = map.remove("value") {
                let (mut entry_preludes, value) = self.lower_call_interps_in_value(value, line)?;
                let value = self.lower_embedded_in_rule_value(value, line, &mut entry_preludes)?;
                map.insert("value".to_string(), value);
                if !entry_preludes.is_empty() {
                    map.insert(
                        "preludes".to_string(),
                        Value::Array(entry_preludes.into_iter().map(task_value).collect()),
                    );
                }
            }
            out.push(Value::Object(map));
        }
        Ok(Value::Array(out))
    }

    fn lower_call_interps_in_subtasks(&mut self, tasks: Value, line: i64) -> Result<Value> {
        let Value::Array(items) = tasks else {
            return Ok(tasks);
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            match item {
                Value::Object(map) => {
                    out.push(task_value(self.lower_call_interps_in_task(map, line)?))
                }
                other => out.push(other),
            }
        }
        Ok(Value::Array(out))
    }

    fn lower_call_interps_in_value(
        &mut self,
        value: Value,
        line: i64,
    ) -> Result<(Vec<Task>, Value)> {
        match value {
            Value::String(s) => {
                let (preludes, s) = self.lower_call_interps_in_string(&s, line)?;
                Ok((preludes, Value::String(s)))
            }
            Value::Array(items) => {
                let mut preludes = Vec::new();
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let (mut p, item) = self.lower_call_interps_in_value(item, line)?;
                    preludes.append(&mut p);
                    out.push(item);
                }
                Ok((preludes, Value::Array(out)))
            }
            Value::Object(map) => {
                // A `@`/`@@` wherever it sits (an argument, another rule's value) lowers its rules as
                // a statement's would: rule values run per match, with the captures bound.
                let rules = matches!(map.get("cmd").and_then(Value::as_str), Some("replace"));
                let mut preludes = Vec::new();
                let mut out = Map::new();
                for (k, v) in map {
                    let v = if rules && k == "maps" {
                        self.lower_replacement_maps(v, line, &mut preludes)?
                    } else {
                        let (mut p, v) = self.lower_call_interps_in_value(v, line)?;
                        preludes.append(&mut p);
                        v
                    };
                    out.insert(k, v);
                }
                Ok((preludes, Value::Object(out)))
            }
            other => Ok((Vec::new(), other)),
        }
    }

    /// Scans a string for `{ f(...) }` call interpolations, lowering each to a prelude task plus a
    /// `{temp}` reference. Plain keys, indexing (`{x[i]}`), and special keys are left untouched.
    fn lower_call_interps_in_string(
        &mut self,
        s: &str,
        line: i64,
    ) -> Result<(Vec<Task>, String)> {
        if !s.contains('(') {
            return Ok((Vec::new(), s.to_string()));
        }
        let chars: Vec<char> = s.chars().collect();
        let mut preludes = Vec::new();
        let mut out = String::new();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == crate::common::ESCAPE && matches!(chars.get(i + 1), Some('{') | Some('}')) {
                out.push(c);
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '{' {
                if let Some(close) = crate::interp::matching_close(&chars, i) {
                    let content: String = chars[i + 1..close].iter().collect();
                    if let Some((mut p, temp)) = self.try_lower_call_segment(&content, line)? {
                        preludes.append(&mut p);
                        out.push('{');
                        out.push_str(&temp);
                        out.push('}');
                        i = close + 1;
                        continue;
                    }
                    out.extend(&chars[i..=close]);
                    i = close + 1;
                    continue;
                }
            }
            out.push(c);
            i += 1;
        }
        Ok((preludes, out))
    }

    /// If `content` is exactly a value-producing call (`f(...)`, or a builtin like `shell(...)`),
    /// lowers it: any nested call interpolations in its arguments become preludes too, then the call
    /// itself runs into a fresh temp. Returns `(prelude tasks, temp name)`, or `None` when `content`
    /// is not a call (a plain key, an index expression, …) so the segment is left verbatim.
    fn try_lower_call_segment(
        &mut self,
        content: &str,
        line: i64,
    ) -> Result<Option<(Vec<Task>, String)>> {
        let mut sub = NewParser::new(content);
        sub.temp_counter = self.temp_counter;
        let Ok(expr) = sub.parse_expr(BareStop::Statement) else {
            return Ok(None);
        };
        self.temp_counter = sub.temp_counter;
        sub.skip_ws_and_comments();
        if !sub.eof() {
            return Ok(None);
        }
        // `{return(v)}`: a block whose value is interpolated.
        if let ParsedExpr::Block { task, temp } = expr {
            return Ok(Some((vec![task], temp)));
        }
        let ParsedExpr::Call {
            name,
            args,
            positional,
            ..
        } = expr
        else {
            return Ok(None);
        };
        let mut preludes = Vec::new();
        let mut new_args = Vec::new();
        for (k, v) in args {
            let (mut p, v) = self.lower_call_interps_in_value(v, line)?;
            preludes.append(&mut p);
            new_args.push((k, v));
        }
        let mut new_positional = Vec::new();
        for v in positional {
            let (mut p, v) = self.lower_call_interps_in_value(v, line)?;
            preludes.append(&mut p);
            new_positional.push(v);
        }
        let temp = self.synthetic_temp(&format!("call_{name}"));
        // A builtin dispatches by name; anything else is a function call, resolved at run time like a
        // statement-position call — so a `define` later in the file still works (functions are
        // global). A name that is neither is caught as an unknown function during validation.
        let task = if is_builtin_command(&name) {
            lower_call_values(name, new_args, new_positional, line, Some(temp.clone()))?
        } else {
            function_takes_named_args(&name, &new_positional, line)?;
            call_function_task(Some(temp.clone()), name, new_args, line)
        };
        preludes.push(task);
        Ok(Some((preludes, temp)))
    }

    fn parse_statement_unit_inner(&mut self) -> Result<Task> {
        self.skip_ws_and_comments();
        if self.starts_keyword("define") {
            self.parse_function_definition()?;
            return Ok(declaration_task(self.line));
        }
        if self.starts_keyword("loop") || self.starts_keyword("atom") {
            return self.parse_prefixed_proc(None);
        }
        if self.is_proc_start() && self.consume_char('{') {
            let line = self.line;
            let tasks = self.parse_statement_list('}')?;
            return Ok(proc_task(line, tasks));
        }
        if matches!(self.peek_char(), Some(')' | '}')) {
            return Ok(declaration_task(self.line));
        }
        if let Some(task) = self.try_parse_destructure_assignment()? {
            return Ok(task);
        }
        if let Some(task) = self.try_parse_index_assignment()? {
            return Ok(task);
        }
        if self.starts_call_named("return") {
            return self.parse_return();
        }
        // `> value` prints it.
        if self.peek_char() == Some('>') {
            let line = self.line;
            self.next_char();
            self.skip_inline_ws_and_comments();
            let text = expr_to_value(self.parse_operand(BareStop::Statement)?)?;
            return lower_call_values("print".to_string(), vec![("text".to_string(), text)], Vec::new(), line, None);
        }
        if let Some(targets) = self.try_parse_assignment_targets()? {
            let line = self.line;
            // `name = ~` removes the key, as `name[k] = ~` removes an element.
            let checkpoint = (self.pos, self.line);
            self.skip_inline_ws_and_comments();
            let removes = self.peek_char() == Some('~')
                && self.input[self.pos + 1..].chars().next().is_none_or(|c| c.is_whitespace() || matches!(c, ')' | '}'));
            if !removes {
                (self.pos, self.line) = checkpoint;
            } else {
                self.next_char();
                let wildcards = targets
                    .iter()
                    .map(|key| Value::String(crate::common::escape_pattern_text(key)))
                    .collect();
                return Ok(task_obj("delete", line, vec![("wildcards".to_string(), Value::Array(wildcards))]));
            }
            // `name =@ rules` is `name = {name} @ rules`.
            if self.peek_char() == Some('@') && targets.len() == 1 {
                let item = ParsedExpr::Value(insert_ref_value(&targets[0]));
                let expr = self.parse_replacement_suffix(item)?;
                return self.lower_assignment(targets, line, expr);
            }
            // `name = { … }`: a block whose `return(…)` sets `name`, alone or joined with others
            // by a parallel operator.
            self.skip_inline_ws_and_comments();
            if self.starts_value_block() {
                let [target] = targets.as_slice() else {
                    return Err(self.error("a block sets one key with 'return(…)'; assign it to one name"));
                };
                let target = target.clone();
                let key = target.clone();
                let mut group = self.parse_parallel_with(&mut |parser| {
                    parser.skip_inline_ws_and_comments();
                    if !parser.starts_value_block() {
                        return Err(parser.error(&format!(
                            "'{target} = …' joins blocks here; write this side as a block too: {{ … return(…) }}"
                        )));
                    }
                    parser.next_block_returns = Some(ReturnTo::Key(target.clone()));
                    parser.parse_statement_unit()
                })?;
                group.insert("returns".to_string(), Value::String(key));
                return Ok(group);
            }
            if let Some(task) = self.try_parse_scoped_proc_assignment(targets.clone(), line)? {
                return Ok(task);
            }
            let expr = self.parse_expr(BareStop::Statement)?;
            return self.lower_assignment(targets, line, expr);
        }
        // A statement can never *begin* with `?(`: a match is a postfix operator that needs a
        // subject in front of it (`subject ?( pattern : tasks ... )`). Reaching here with `?(`
        // almost always means a match was written as the right-hand side of an assignment — e.g.
        // `x = subject ?( ... )` — where the assignment consumed `subject` and orphaned the `?(`. A
        // match is a *statement* that runs the matching tasks, not an expression that yields a
        // value, so it can't be assigned. Diagnose that specifically instead of falling through to
        // the generic "bare value is not a statement" error, which misleadingly tells the user to
        // "store a value with 'name = ...'" when they already did.
        if self.input[self.pos..].starts_with('?') {
            return Err(self.error("'?' needs a subject in front of it: 'subject ?( pattern : … )'"));
        }
        let expr = self.parse_expr(BareStop::Statement)?;
        self.skip_inline_ws_and_comments();
        if self.consume_char('?') {
            return self.lower_match(expr);
        }
        match expr {
            ParsedExpr::Call {
                name,
                args,
                positional,
                line,
            } => {
                // A call used as a bare statement (no `out =`) mirrors the assignment dispatch
                // below, but with no output to bind. Built-ins run for their effect; a function
                // call discards its return value (the analyzer rejects that for functions that
                // actually call `return`); a no-keyword call is a named-proc invocation.
                if is_builtin_command(&name)
                    || matches!(
                        name.as_str(),
                        "proc" | "parallel_wait" | "parallel_race" | "parallel_one_sided"
                    )
                {
                    Ok(lower_call_values(name, args, positional, line, None)?)
                } else if !args.is_empty() || self.is_function(&name) {
                    function_takes_named_args(&name, &positional, line)?;
                    // Run for its effect; the analyzer rejects this for a function that returns.
                    let mut task = call_function_task(Some(crate::common::DISCARD.to_string()), name, args, line);
                    task.insert("bare".to_string(), Value::Bool(true));
                    Ok(task)
                } else {
                    Ok(call_proc_task(Vec::new(), name, positional, line)?)
                }
            }
            ParsedExpr::Value(other) => Err(self.error(&bare_statement_error(&other))),
            ParsedExpr::Length { .. }
            | ParsedExpr::Block { .. }
            | ParsedExpr::Replacement { .. } => Err(self.error(
                "this expression produces a value but has no effect as a statement; bind it with \
                 'name = ...' or pass it as a command argument",
            )),
        }
    }

    fn lower_assignment(
        &mut self,
        targets: Vec<String>,
        line: i64,
        expr: ParsedExpr,
    ) -> Result<Task> {
        match expr {
            ParsedExpr::Block { task, temp } => {
                let [target] = targets.as_slice() else {
                    return Err(anyhow!("line {line}: a block has one value; assign it to one name"));
                };
                let assign = assign_task(target.clone(), insert_ref_value(&temp), line);
                Ok(lowered_proc_task(line, vec![task, assign]))
            }
            ParsedExpr::Call {
                name,
                args,
                positional,
                line,
            } => {
                if let Some((mode, body_line, tasks)) = self.try_parse_proc_suffix()? {
                    if args.iter().any(|(key, _)| !key.starts_with("__positional")) {
                        return Err(anyhow!(
                            "line {line}: named proc definitions use positional read keys, not keyword arguments"
                        ));
                    }
                    let inputs = positional_values_to_keys(&positional, line)?;
                    let proc = NamedProc {
                        inputs: inputs.clone(),
                        outputs: targets.clone(),
                        atom: mode.atom,
                        line,
                        body: scoped_proc_task(
                            body_line,
                            tasks,
                            inputs,
                            targets,
                            mode.atom,
                            mode.looping,
                        ),
                    };
                    if self.named_procs.insert(name.clone(), proc).is_some() {
                        return Err(anyhow!("line {line}: named proc '{name}' is defined twice"));
                    }
                    return Ok(declaration_task(line));
                }
                if is_builtin_command(&name) {
                    if targets.len() != 1 {
                        return Err(anyhow!(
                            "line {line}: built-in command '{name}' has one output"
                        ));
                    }
                    lower_call_values(name, args, positional, line, Some(targets[0].clone()))
                } else if !args.is_empty() || self.is_function(&name) {
                    function_takes_named_args(&name, &positional, line)?;
                    if targets.len() != 1 {
                        return Err(anyhow!("line {line}: function calls produce one output"));
                    }
                    Ok(call_function_task(Some(targets[0].clone()), name, args, line))
                } else {
                    Ok(call_proc_task(targets, name, positional, line)?)
                }
            }
            ParsedExpr::Length { name, line } => {
                if targets.len() != 1 {
                    return Err(anyhow!(
                        "line {line}: length expressions produce one output"
                    ));
                }
                Ok(task_obj(
                    "math",
                    line,
                    vec![
                        (
                            "expression".to_string(),
                            Value::String(format!("length({name})")),
                        ),
                        ("output_name".to_string(), Value::String(targets[0].clone())),
                    ],
                ))
            }
            ParsedExpr::Replacement { item, maps, repeat, line } => {
                if targets.len() != 1 {
                    return Err(anyhow!(
                        "line {line}: replacement expressions produce one output"
                    ));
                }
                let (mut prelude, item) = self.lower_expr_to_runtime_value(*item)?;
                let task = replacement_task(line, item, targets[0].clone(), maps, repeat);
                if prelude.is_empty() {
                    Ok(task)
                } else {
                    prelude.push(task);
                    Ok(lowered_proc_task(line, prelude))
                }
            }
            ParsedExpr::Value(item) => {
                if targets.len() != 1 {
                    return Err(anyhow!("line {line}: plain assignment has one output"));
                }
                Ok(assign_task(targets[0].clone(), item, line))
            }
        }
    }

    fn lower_match(&mut self, subject: ParsedExpr) -> Result<Task> {
        let line = self.line;
        let (mut prelude, subject) = self.lower_expr_to_runtime_value(subject)?;
        let cases = self.parse_cases("?", |parser| {
            parser.skip_inline_ws_and_comments();
            if parser.eof() || matches!(parser.peek_char(), Some(')' | '}')) {
                return Err(parser.unexpected("a statement"));
            }
            if parser.peek_char() == Some('{') {
                parser.next_block_returns = parser.returns.last().cloned();
                parser.parse_statement_unit()
            } else {
                parser.parse_parallel_statement()
            }
        })?;
        let single = cases.len() == 1;
        let mut cases: Vec<Value> = cases
            .into_iter()
            .map(|(pattern, task)| case_value(pattern, vec![task]))
            .collect();
        // One case leaves a subject it does not match alone.
        if single {
            cases.push(case_value(Value::String("+".to_string()), Vec::new()));
        }
        let mut out = Vec::new();
        out.append(&mut prelude);
        out.push(task_obj(
            "match",
            line,
            vec![
                ("text".to_string(), subject),
                ("cases".to_string(), Value::Array(cases)),
            ],
        ));
        Ok(lowered_proc_task(line, out))
    }

    fn lower_expr_to_runtime_value(&mut self, expr: ParsedExpr) -> Result<(Vec<Task>, Value)> {
        match expr {
            ParsedExpr::Length { name, line } => {
                let temp = self.synthetic_temp("length");
                Ok((
                    vec![task_obj(
                        "math",
                        line,
                        vec![
                            (
                                "input".to_string(),
                                Value::String(format!("length({name})")),
                            ),
                            ("output_name".to_string(), Value::String(temp.clone())),
                        ],
                    )],
                    insert_ref_value(&temp),
                ))
            }
            ParsedExpr::Block { task, temp } => Ok((vec![task], insert_ref_value(&temp))),
            ParsedExpr::Replacement { item, maps, repeat, line } => {
                let temp = self.synthetic_temp("replace");
                let (mut prelude, item) = self.lower_expr_to_runtime_value(*item)?;
                prelude.push(replacement_task(line, item, temp.clone(), maps, repeat));
                Ok((prelude, insert_ref_value(&temp)))
            }
            other => Ok((Vec::new(), expr_to_value(other)?)),
        }
    }

    /// A whole match or rule pattern: `!` binds tighter than `&`, `&` tighter than `|`.
    fn parse_pattern(&mut self) -> Result<Value> {
        let outer = std::mem::replace(&mut self.in_pattern, true);
        let pattern = self.parse_pattern_or(BareStop::MatchPattern);
        self.in_pattern = outer;
        pattern
    }

    /// Reads a pattern operator. In a list, whitespace separates elements, so there the operator
    /// must follow its operand directly; a spaced `|` starts the next element (`[* |{list}]`).
    fn consume_pattern_operator(&mut self, op: char, stop: BareStop) -> bool {
        let checkpoint = (self.pos, self.line);
        self.skip_inline_ws_and_comments();
        let spaced = self.pos != checkpoint.0;
        if self.peek_char() == Some(op) && !(spaced && matches!(stop, BareStop::List)) {
            self.next_char();
            return true;
        }
        (self.pos, self.line) = checkpoint;
        false
    }

    fn parse_pattern_or(&mut self, stop: BareStop) -> Result<Value> {
        let mut terms = vec![self.parse_pattern_and(stop)?];
        while self.consume_pattern_operator('|', stop) {
            terms.push(self.parse_pattern_and(stop)?);
        }
        Ok(pattern_node(crate::common::PATTERN_OR, terms))
    }

    fn parse_pattern_and(&mut self, stop: BareStop) -> Result<Value> {
        let mut terms = vec![self.parse_pattern_unary(stop)?];
        while self.consume_pattern_operator('&', stop) {
            terms.push(self.parse_pattern_unary(stop)?);
        }
        Ok(pattern_node(crate::common::PATTERN_AND, terms))
    }

    fn parse_pattern_unary(&mut self, stop: BareStop) -> Result<Value> {
        self.skip_ws_and_comments();
        if self.consume_char('!') {
            let negated = self.parse_pattern_unary(stop)?;
            let mut node = Map::new();
            node.insert(crate::common::PATTERN_NOT.to_string(), negated);
            return Ok(Value::Object(node));
        }
        match self.peek_char() {
            // `|{list}`: the list's elements, each matched literally, as alternatives.
            Some('|') => {
                self.next_char();
                let list = expr_to_value(self.parse_operand(stop)?)?;
                let mut node = Map::new();
                node.insert(crate::common::PATTERN_OR.to_string(), list);
                Ok(Value::Object(node))
            }
            Some('(') if !self.parens_hold_object() => {
                let open_line = self.line;
                self.next_char();
                let inner = self.parse_pattern_or(BareStop::MatchPattern)?;
                self.skip_ws_and_comments();
                if !self.consume_char(')') {
                    return Err(anyhow!("line {open_line}: expected ')' to close this '(' group"));
                }
                Ok(inner)
            }
            _ => expr_to_value(self.parse_operand(stop)?),
        }
    }

    /// Whether the `(` at the cursor opens an object rather than a group: `()`, or a `=`, `**`,
    /// `++` or `{x}...` at its top level.
    fn parens_hold_object(&self) -> bool {
        let chars: Vec<char> = self.input[self.pos..].chars().collect();
        let mut depth = 0usize;
        let mut quote = None;
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '\\' {
                i += 2;
                continue;
            }
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match c {
                '\'' | '"' => quote = Some(c),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return chars[1..i].iter().all(|c| c.is_whitespace());
                    }
                    // A `{x}...` entry spreads an object's entries.
                    if c == '}' && depth == 1 && chars[i + 1..].starts_with(&['.', '.', '.']) {
                        return true;
                    }
                }
                '=' if depth == 1 => return true,
                '*' | '+' if depth == 1 && chars.get(i + 1) == Some(&c) => {
                    let before = chars[i - 1];
                    let after = chars.get(i + 2).copied().unwrap_or(' ');
                    if (before.is_whitespace() || before == '(' || before == ',')
                        && (after.is_whitespace() || after == ')' || after == ',')
                    {
                        return true;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// `{x}...` as a list element or object entry, in a pattern or a value: the interpolation,
    /// whose list elements or object entries stand in its place.
    fn try_parse_spread(&mut self) -> Result<Option<Value>> {
        if self.peek_char() != Some('{') {
            return Ok(None);
        }
        let chars: Vec<char> = self.input[self.pos..].chars().collect();
        let Some(close) = source_matching_close(&chars, 0) else {
            return Ok(None);
        };
        let after: String = chars[close + 1..].iter().take(4).collect();
        let Some(rest) = after.strip_prefix("...") else {
            return Ok(None);
        };
        if !rest.chars().next().is_none_or(|c| c.is_whitespace() || matches!(c, ']' | ')' | ',')) {
            return Ok(None);
        }
        let raw: String = chars[..=close].iter().collect();
        for _ in 0..close + 4 {
            self.next_char();
        }
        let text = crate::common::unescape_source(&raw, false).map_err(|e| self.error(&format!("{e:#}")))?;
        Ok(Some(Value::String(text)))
    }

    fn parse_expr(&mut self, stop: BareStop) -> Result<ParsedExpr> {
        if self.in_pattern {
            return self.parse_pattern_or(stop).map(ParsedExpr::Value);
        }
        self.parse_operand(stop)
    }

    /// A value with its `@`/`@@` suffixes.
    fn parse_operand(&mut self, stop: BareStop) -> Result<ParsedExpr> {
        self.skip_ws_and_comments();
        let Some(ch) = self.peek_char() else {
            return Err(self.error("Expected expression"));
        };
        // `< prompt` asks for text.
        if !self.in_pattern && self.starts_input_marker() {
            let line = self.line;
            self.next_char();
            self.skip_inline_ws_and_comments();
            let prompt = expr_to_value(self.parse_operand(stop)?)?;
            return input_call(None, prompt, line);
        }
        let mut expr = match ch {
            // `#( … )` is math: its body is math source, which the `math` command parses and the
            // analyzer checks (`math::parse_expression`).
            '#' if self.peek_nth_char(1) == Some('(') => {
                let line = self.line;
                let source = self.parse_math_source()?;
                Ok(math_call(source, line))
            }
            '\'' | '"' => self
                .parse_string()
                .map(|s| ParsedExpr::Value(Value::String(s))),
            '[' => self.parse_list(stop).map(ParsedExpr::Value),
            '(' => self.parse_object().map(ParsedExpr::Value),
            '{' if self.is_proc_start() => {
                let line = self.line;
                let temp = self.synthetic_temp("block");
                self.next_char();
                self.next_block_returns = Some(ReturnTo::Key(temp.clone()));
                let tasks = self.parse_statement_list('}')?;
                let mut task = proc_task(line, tasks);
                task.insert("returns".to_string(), Value::String(temp.clone()));
                Ok(ParsedExpr::Block { task, temp })
            }
            // `return(v)` as a value is the one-statement block `{ return(v) }`: its value is `v`.
            _ if self.starts_call_named("return") => {
                let line = self.line;
                let temp = self.synthetic_temp("block");
                self.returns.push(ReturnTo::Key(temp.clone()));
                let statement = self.parse_return();
                self.returns.pop();
                let mut task = proc_task(line, vec![statement?]);
                task.insert("returns".to_string(), Value::String(temp.clone()));
                Ok(ParsedExpr::Block { task, temp })
            }
            _ if is_ident_start(ch) => {
                let start = self.pos;
                let ident = self.scan_identifier();
                self.skip_inline_ws_and_comments();
                if ident == "length" && self.peek_char() == Some('(') {
                    self.pos = start;
                    self.parse_length_expr()
                } else if self.peek_char() == Some('(') {
                    self.pos = start;
                    self.parse_call_expr()
                } else {
                    self.pos = start;
                    self.parse_bare(stop).map(ParsedExpr::Value)
                }
            }
            _ => self.parse_bare(stop).map(ParsedExpr::Value),
        }?;
        // A pattern's own values take no suffix: there `@` would be text.
        if self.in_pattern {
            return Ok(expr);
        }
        loop {
            let checkpoint = (self.pos, self.line);
            self.skip_inline_ws_and_comments();
            // `options < prompt` asks for a choice; `default < prompt` for text, prefilled.
            if self.starts_input_marker() {
                let line = self.line;
                self.next_char();
                self.skip_inline_ws_and_comments();
                let prompt = expr_to_value(self.parse_operand(stop)?)?;
                expr = input_call(Some(expr), prompt, line)?;
                continue;
            }
            if !self.is_replacement_start() {
                (self.pos, self.line) = checkpoint;
                break;
            }
            expr = self.parse_replacement_suffix(expr)?;
        }
        Ok(expr)
    }

    /// The source between `#(` and its matching `)`. Parentheses nest; a `{…}` interpolation is
    /// skipped whole, so a call inside one (`{f(x)}`) cannot close the expression.
    fn parse_math_source(&mut self) -> Result<String> {
        let open_line = self.line;
        self.next_char();
        self.next_char();
        let start = self.pos;
        let (mut parens, mut braces) = (1usize, 0usize);
        while let Some(ch) = self.peek_char() {
            match ch {
                '{' => braces += 1,
                '}' if braces > 0 => braces -= 1,
                '(' if braces == 0 => parens += 1,
                ')' if braces == 0 => {
                    parens -= 1;
                    if parens == 0 {
                        let source = self.input[start..self.pos].trim().to_string();
                        self.next_char();
                        if source.is_empty() {
                            return Err(anyhow!("line {open_line}: '#()' is empty; write the math inside, e.g. #(1 + 2)"));
                        }
                        return Ok(source);
                    }
                }
                _ => {}
            }
            self.next_char();
        }
        Err(anyhow!("line {open_line}: unclosed '#(' : expected ')' to close this math"))
    }

    /// `<` followed by whitespace or a quote: input. Attached to text it is a character (`<summary>`).
    fn starts_input_marker(&self) -> bool {
        let mut chars = self.input[self.pos..].chars();
        chars.next() == Some('<') && chars.next().is_some_and(|c| c.is_whitespace() || matches!(c, '\'' | '"'))
    }

    /// `@` or `@@` followed by whitespace or `(`: a replacement. `@` elsewhere is text (`a@b.c`).
    fn is_replacement_start(&self) -> bool {
        let rest = self.input[self.pos..].strip_prefix('@');
        let Some(rest) = rest.map(|r| r.strip_prefix('@').unwrap_or(r)) else {
            return false;
        };
        rest.chars().next().is_some_and(|c| c == '(' || c.is_whitespace())
    }

    fn parse_replacement_suffix(&mut self, item: ParsedExpr) -> Result<ParsedExpr> {
        let line = self.line;
        self.expect_char('@')?;
        let repeat = self.consume_char('@');
        let opener = if repeat { "@@" } else { "@" };
        let cases = self.parse_cases(opener, |parser| {
            parser.skip_inline_ws_and_comments();
            expr_to_value(parser.parse_expr(BareStop::ReplacementValue)?)
        })?;
        let single = cases.len() == 1;
        let mut maps: Vec<Value> = cases
            .into_iter()
            .map(|(pattern, value)| rule_value(pattern, value))
            .collect();
        // One rule leaves a value it does not match as it is, as `@@` does with any rules.
        if single && !repeat {
            maps.push(rule_value(Value::String("*".to_string()), Value::String("{1}".to_string())));
        }
        Ok(ParsedExpr::Replacement { item: Box::new(item), maps, repeat, line })
    }

    /// The cases after `?`, `@` or `@@`: `( pattern : body … )`, or one case without the list,
    /// `pattern : body`, the `:` optional (`?(pattern) body`, `@(pattern) value`).
    fn parse_cases<T>(
        &mut self,
        opener: &str,
        mut body: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<(Value, T)>> {
        let open_line = self.line;
        self.skip_inline_ws_and_comments();
        let checkpoint = (self.pos, self.line, self.temp_counter);
        // Only `( … )` can be the case list; anything else is the single case.
        let maybe_list = self.peek_char() == Some('(');
        match self.parse_pattern() {
            Ok(pattern) => {
                self.skip_inline_ws_and_comments();
                let colon = self.consume_char(':');
                if colon || !self.at_statement_end() {
                    return Ok(vec![(pattern, body(self)?)]);
                }
                if !maybe_list {
                    return Err(self.unexpected("':'"));
                }
            }
            Err(error) if !maybe_list => return Err(error),
            Err(_) => {}
        }
        (self.pos, self.line, self.temp_counter) = checkpoint;
        self.expect_char('(')?;
        let mut cases = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(')') {
                break;
            }
            self.check_unclosed(open_line, opener, "')' to close these cases")?;
            let pattern = self.parse_pattern()?;
            self.skip_inline_ws_and_comments();
            if !self.consume_char(':') {
                let error = self.unexpected("':'");
                return Err(anyhow!("{error:#} in the '{opener}(' from line {open_line}"));
            }
            cases.push((pattern, body(self)?));
            self.skip_ws_and_comments();
            let _ = self.consume_char(',');
        }
        Ok(cases)
    }

    fn at_statement_end(&self) -> bool {
        self.input[self.pos..].chars().next().is_none_or(|c| c == '\n' || c == ')' || c == '}')
            || self.starts_comment()
    }

    fn parse_call_expr(&mut self) -> Result<ParsedExpr> {
        let line = self.line;
        let name = self.scan_identifier();
        if name == "math" {
            return Err(self.error("math is written '#( … )', e.g. 'x = #({a} + 1)'"));
        }
        self.skip_inline_ws_and_comments();
        let open_line = self.line;
        self.expect_char('(')?;
        let mut args = Vec::new();
        let mut positional = Vec::new();
        // For the message about an unnamed value: the source of the named argument just before
        // the first one, and of the unnamed values that follow it.
        let mut last_named: Option<(String, String)> = None;
        let mut stray: Option<(Option<(String, String)>, Vec<String>)> = None;
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(')') {
                break;
            }
            self.check_unclosed(open_line, "(", "')' to close this argument list")?;
            if let Some(key) = self.try_parse_arg_key()? {
                let start = self.pos;
                let value = if key == "tasks" {
                    Value::Array(
                        self.parse_tasks_value()?
                            .into_iter()
                            .map(task_value)
                            .collect(),
                    )
                } else {
                    self.skip_ws_and_comments();
                    if matches!(self.peek_char(), Some(')' | ',') | None) {
                        return Err(self.error(&format!("'{key} =' is missing its value")));
                    }
                    expr_to_value(self.parse_expr(BareStop::Arg)?)?
                };
                last_named = Some((key.clone(), self.input[start..self.pos].trim().to_string()));
                args.push((key, value));
            } else {
                let start = self.pos;
                positional.push(expr_to_value(self.parse_expr(BareStop::Arg)?)?);
                let source = self.input[start..self.pos].trim().to_string();
                match &mut stray {
                    Some((_, values)) => values.push(source),
                    None => stray = Some((last_named.take(), vec![source])),
                }
                self.skip_ws_and_comments();
                let _ = self.consume_char(',');
                continue;
            }
            last_named = last_named.filter(|_| stray.is_none());
            self.skip_ws_and_comments();
            let _ = self.consume_char(',');
        }
        // A builtin takes named arguments only (the special forms aside). Another name may be a
        // named proc, called with unnamed inputs, or a function, called with named arguments, so
        // only a mix of the two is certain to be wrong there.
        if let Some((before, values)) = stray {
            let builtin = is_builtin_command(&name) && !unnamed_arg_command(&name);
            if builtin || !args.is_empty() {
                return Err(anyhow!("line {line}: {}", unnamed_value_message(&name, before, &values)));
            }
        }
        let (args, positional) = map_builtin_positional_args(&name, args, positional, line)?;
        Ok(ParsedExpr::Call {
            name,
            args,
            positional,
            line,
        })
    }

    fn parse_length_expr(&mut self) -> Result<ParsedExpr> {
        let line = self.line;
        let name = self.scan_identifier();
        if name != "length" {
            return Err(self.error("Expected length expression"));
        }
        self.skip_inline_ws_and_comments();
        self.expect_char('(')?;
        self.skip_ws_and_comments();
        let key = self.parse_key_until(')')?;
        self.expect_char(')')?;
        Ok(ParsedExpr::Length { name: key, line })
    }

    fn parse_tasks_value(&mut self) -> Result<Vec<Task>> {
        self.skip_ws_and_comments();
        if self.consume_char('{') {
            return self.parse_statement_list('}');
        }
        self.expect_char('[')?;
        let mut tasks = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(']') {
                break;
            }
            tasks.push(self.parse_parallel_statement()?);
            self.skip_ws_and_comments();
            let _ = self.consume_char(',');
        }
        Ok(tasks)
    }

    /// Guards the element/entry position of a bracketed construct (`[`, `(`, `?(`, `@(`).
    ///
    /// A closing delimiter belonging to an *enclosing* construct — or end of input — can never
    /// begin an element there: bare values contain none of `)`, `}`, `]`, and a pattern or argument
    /// that starts with one would have to be quoted. So reaching one means this construct's own
    /// closer was never written. Without this check the parser keeps swallowing the rest of the
    /// file as content and finally fails on the first token that cannot be a value, blaming a line
    /// that is often far below the mistake. Fail here instead, naming the line the construct opened
    /// on — that is the line to go fix.
    fn check_unclosed(&mut self, open_line: i64, opener: &str, expected: &str) -> Result<()> {
        if matches!(self.peek_char(), None | Some(')' | '}' | ']')) {
            return Err(self.error(&format!(
                "unclosed '{opener}' from line {open_line}: expected {expected}"
            )));
        }
        Ok(())
    }

    /// Consumes the ':' between a rule's pattern and its body. When it is missing, the likeliest
    /// cause is not a typo in this rule but a missing ')' above it: the parser ran past the end of
    /// the rules and read the following statement as another pattern. `x = 1` has no ':', so that
    /// is where it stops — pointing at the statement rather than at the construct that swallowed
    /// it. Name both.
    fn parse_list(&mut self, _stop: BareStop) -> Result<Value> {
        let open_line = self.line;
        self.expect_char('[')?;
        let mut values = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(']') {
                break;
            }
            self.check_unclosed(open_line, "[", "']' to close this list")?;
            if let Some(spread) = self.try_parse_spread()? {
                let mut node = Map::new();
                node.insert(crate::common::SPREAD.to_string(), spread);
                values.push(Value::Object(node));
            } else {
                values.push(expr_to_value(self.parse_expr(BareStop::List)?)?);
            }
            self.skip_ws_and_comments();
            let _ = self.consume_char(',');
        }
        Ok(Value::Array(values))
    }

    fn parse_object(&mut self) -> Result<Value> {
        let open_line = self.line;
        self.expect_char('(')?;
        let mut map = Map::new();
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(')') {
                break;
            }
            if let Some(spread) = self.try_parse_spread()? {
                let key = format!("{}{}", crate::common::SPREAD, map.len());
                map.insert(key, spread);
                let _ = self.consume_char(',');
                continue;
            }
            let rest = &self.input[self.pos..];
            if (rest.starts_with("**") || rest.starts_with("++"))
                && rest[2..].chars().next().is_none_or(|c| c.is_whitespace() || c == ')' || c == ',')
            {
                let marker = rest[..2].to_string();
                if !self.in_pattern {
                    return Err(self.error(&format!(
                        "'{marker}' (any further keys) belongs in a pattern, not in an object value"
                    )));
                }
                if map.contains_key(crate::common::OBJECT_PATTERN_REST) {
                    return Err(self.error("an object pattern allows one '**' or '++'"));
                }
                self.next_char();
                self.next_char();
                map.insert(crate::common::OBJECT_PATTERN_REST.to_string(), Value::String(marker));
                let _ = self.consume_char(',');
                continue;
            }
            let key = self.parse_object_key(open_line)?;
            self.expect_char('=')?;
            let value = expr_to_value(self.parse_expr(BareStop::Arg)?)?;
            map.insert(key, value);
            self.skip_ws_and_comments();
            let _ = self.consume_char(',');
        }
        Ok(Value::Object(map))
    }

    /// Reads one object entry's key, up to its `=`. Unlike the general `parse_key_until('=')`, this
    /// is *bounded*: a top-level `)` (this object's own closer) or end of input arriving before any
    /// `=` means the entry has no `=`, so the `(...)` is not a valid `(key = value ...)` object.
    /// Without the bound, the scan runs past the `)` hunting for an `=` on some later line and the
    /// parse dies far downstream with a baffling message. Braces are tracked so an `=`/`)` inside a
    /// `{...}` interpolation in the key doesn't count. The usual trigger is an unquoted string
    /// pattern like `(*)` in a match/replace rule, which must be quoted: `'(*)'`.
    fn parse_object_key(&mut self, open_line: i64) -> Result<String> {
        self.skip_ws_and_comments();
        if matches!(self.peek_char(), Some('\'' | '"')) {
            let key = self.parse_string()?;
            self.skip_inline_ws_and_comments();
            return Ok(key);
        }
        let start = self.pos;
        let mut depth: i32 = 0;
        loop {
            match self.peek_char() {
                Some('{') => depth += 1,
                Some('}') if depth > 0 => depth -= 1,
                Some('=') if depth == 0 => break,
                Some(')') if depth == 0 => {
                    return Err(self.error(&format!(
                        "'(' from line {open_line} opens an object, but this entry has no '=' \
                         (an object is '(key = value ...)'). If you meant a literal string such as \
                         a match or replace pattern, quote it: '(*)' not (*)."
                    )));
                }
                // An unquoted key can hold none of these, so meeting one before the `=` means this
                // is not a key at all — most often a following statement being read as one because
                // the object above was never closed. Without this the scan takes the `=` out of
                // `print(text = hi)` as the entry's `=` and that call's `)` as the object's, and the
                // program parses into something the author never wrote.
                Some('(' | '[' | ']') if depth == 0 => {
                    return Err(self.error(&format!(
                        "expected 'key = value' here, for the object opened by the '(' on line \
                         {open_line}, but this is not a key. If the object was meant to end \
                         earlier, it is missing its ')'."
                    )));
                }
                None => {
                    return Err(self.error(&format!(
                        "'(' from line {open_line} opens an object that is never closed; expected \
                         '=' then ')'."
                    )));
                }
                _ => {}
            }
            self.next_char();
        }
        parse_key_text_new(self.input[start..self.pos].trim())
    }

    fn parse_function_definition(&mut self) -> Result<()> {
        let line = self.line;
        self.expect_keyword("define")?;
        self.skip_inline_ws_and_comments();
        let name = self.scan_identifier();
        self.skip_inline_ws_and_comments();
        self.expect_char('(')?;
        let mut params = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(')') {
                break;
            }
            let param_name = self.parse_key_until_any(&['=', ',', ')'])?;
            // The name scan stops at whitespace, so `suffix = '!'` leaves the cursor on the space
            // rather than on the `=`. Step over it before looking for the default.
            self.skip_inline_ws_and_comments();
            let default = if self.consume_char('=') {
                Some(expr_to_value(self.parse_expr(BareStop::Arg)?)?)
            } else {
                None
            };
            params.push(FunctionParam {
                name: param_name,
                default,
            });
            self.skip_ws_and_comments();
            let _ = self.consume_char(',');
        }
        self.next_block_returns = Some(ReturnTo::Key(crate::common::RETURN_KEY.to_string()));
        let suffix = self.parse_required_proc_suffix();
        self.next_block_returns = None;
        let (mode, body_line, tasks) = suffix?;
        let read_keys = params.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        // The arguments live in the call's own state, so the body may reassign them like locals.
        let mut write_keys = read_keys.clone();
        write_keys.push(crate::common::RETURN_KEY.to_string());
        let body = scoped_proc_task(
            body_line,
            tasks,
            read_keys,
            write_keys,
            mode.atom,
            mode.looping,
        );
        let def = FunctionDef {
            params,
            body,
            atom: mode.atom,
            line,
        };
        if self.functions.insert(name.clone(), def).is_some() {
            return Err(anyhow!("line {line}: function '{name}' is defined twice"));
        }
        Ok(())
    }

    fn parse_prefixed_proc(&mut self, outputs: Option<Vec<String>>) -> Result<Task> {
        let line = self.line;
        let mode = self.parse_proc_mode()?;
        // `atom` means the body's writes land all at once when it finishes, which needs a scope to
        // hold them until then. A prefixed block has no key list, so it has no scope and nothing to
        // commit — the runtime would run it as a plain block and the `atom` would mean nothing.
        if mode.atom {
            return Err(self.error(
                "'atom' needs a scope to commit at the end, so it only goes on a proc that names \
                 its keys: 'out = ( in ) atom{ … }', or a 'define'd function",
            ));
        }
        self.skip_inline_ws_and_comments();
        if !self.is_proc_start() {
            return Err(self.error("Expected proc body"));
        }
        self.expect_char('{')?;
        let tasks = self.parse_statement_list('}')?;
        let outputs = outputs.unwrap_or_default();
        Ok(declared_proc_task(
            line,
            tasks,
            Vec::new(),
            outputs,
            mode.atom,
            mode.looping,
            false,
        ))
    }

    fn try_parse_scoped_proc_assignment(
        &mut self,
        outputs: Vec<String>,
        line: i64,
    ) -> Result<Option<Task>> {
        let checkpoint = (self.pos, self.line);
        self.skip_ws_and_comments();
        if self.peek_char() != Some('(') {
            return Ok(None);
        }
        self.expect_char('(')?;
        // Speculative: `name = ( ... )` is a scoped proc only if a `{` body follows. If the
        // parenthesised part doesn't even read as a key list, this is some other `(`-value (an
        // object literal, most often) — rewind and let the value path parse it, so the error comes
        // from there with its own diagnostics rather than from this guess.
        let Ok(inputs) = self.parse_key_list_until(')') else {
            self.pos = checkpoint.0;
            self.line = checkpoint.1;
            return Ok(None);
        };
        self.skip_inline_ws_and_comments();
        let mode = self.parse_optional_proc_mode()?;
        self.skip_inline_ws_and_comments();
        if !self.is_proc_start() {
            self.pos = checkpoint.0;
            self.line = checkpoint.1;
            return Ok(None);
        }
        self.expect_char('{')?;
        self.next_block_returns = Some(ReturnTo::ScopedProc);
        let tasks = self.parse_statement_list('}')?;
        // `+ = (…){ … }` writes nothing out.
        let outputs: Vec<String> = outputs.into_iter().filter(|key| key != crate::common::DISCARD).collect();
        Ok(Some(scoped_proc_task(
            line,
            tasks,
            inputs,
            outputs,
            mode.atom,
            mode.looping,
        )))
    }

    fn try_parse_proc_suffix(&mut self) -> Result<Option<(ProcMode, i64, Vec<Task>)>> {
        let checkpoint = (self.pos, self.line);
        self.skip_inline_ws_and_comments();
        let mode = self.parse_optional_proc_mode()?;
        self.skip_inline_ws_and_comments();
        if !self.is_proc_start() {
            self.pos = checkpoint.0;
            self.line = checkpoint.1;
            return Ok(None);
        }
        let line = self.line;
        self.expect_char('{')?;
        let tasks = self.parse_statement_list('}')?;
        Ok(Some((mode, line, tasks)))
    }

    fn parse_required_proc_suffix(&mut self) -> Result<(ProcMode, i64, Vec<Task>)> {
        self.try_parse_proc_suffix()?
            .ok_or_else(|| self.error("Expected proc body after definition"))
    }

    fn parse_optional_proc_mode(&mut self) -> Result<ProcMode> {
        if self.starts_keyword("loop") || self.starts_keyword("atom") {
            self.parse_proc_mode()
        } else {
            Ok(ProcMode::default())
        }
    }

    fn parse_proc_mode(&mut self) -> Result<ProcMode> {
        if self.starts_keyword("loop") {
            self.expect_keyword("loop")?;
            Ok(ProcMode {
                looping: true,
                atom: false,
            })
        } else if self.starts_keyword("atom") {
            self.expect_keyword("atom")?;
            Ok(ProcMode {
                looping: false,
                atom: true,
            })
        } else {
            Err(self.error("Expected proc mode"))
        }
    }

    fn parse_key_list_until(&mut self, stop: char) -> Result<Vec<String>> {
        let mut keys = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(stop) {
                break;
            }
            let key = self.parse_key_until_any(&[',', stop])?;
            keys.push(key);
            self.skip_ws_and_comments();
            let _ = self.consume_char(',');
        }
        Ok(keys)
    }

    fn parse_key_until_any(&mut self, delimiters: &[char]) -> Result<String> {
        self.skip_ws_and_comments();
        if matches!(self.peek_char(), Some('\'' | '"')) {
            let key = self.parse_string()?;
            self.skip_inline_ws_and_comments();
            return Ok(key);
        }
        let start = self.pos;
        // Whitespace ends a key just as a delimiter does, so a key list can be written with commas
        // or without them — `(a, b)` and `(a b)` are the same list, matching how list, object and
        // argument entries already separate. A bare key cannot contain whitespace anyway (one that
        // needs it has to be quoted, and quoted keys are read above); the exception is an
        // interpolation, where `{player name}` is one key, so spaces inside braces don't split.
        let mut depth: i32 = 0;
        while let Some(ch) = self.peek_char() {
            match ch {
                '{' => depth += 1,
                '}' if depth > 0 => depth -= 1,
                _ if depth == 0 && (delimiters.contains(&ch) || ch.is_whitespace()) => break,
                _ => {}
            }
            self.next_char();
        }
        parse_key_text_new(self.input[start..self.pos].trim())
    }

    /// Splits a written key list (`a, b`, `a b`, or `a,b`) into its keys. Commas are optional —
    /// whitespace separates just as well — and an interpolated key keeps any spaces inside its
    /// braces, so `{first name}, x` is two keys, not three.
    fn split_key_list(text: &str) -> Vec<String> {
        let mut keys = Vec::new();
        let mut current = String::new();
        let mut depth: i32 = 0;
        for ch in text.chars() {
            match ch {
                '{' => depth += 1,
                '}' if depth > 0 => depth -= 1,
                _ if depth == 0 && (ch == ',' || ch.is_whitespace()) => {
                    if !current.is_empty() {
                        keys.push(std::mem::take(&mut current));
                    }
                    continue;
                }
                _ => {}
            }
            current.push(ch);
        }
        if !current.is_empty() {
            keys.push(current);
        }
        keys
    }

    fn try_parse_assignment_targets(&mut self) -> Result<Option<Vec<String>>> {
        if matches!(self.peek_char(), Some('\'' | '"')) {
            let start = self.pos;
            let line = self.line;
            let key = self.parse_string()?;
            self.skip_inline_ws_and_comments();
            if self.consume_char('=') {
                self.line = line;
                return Ok(Some(vec![key]));
            }
            self.pos = start;
            self.line = line;
            return Ok(None);
        }
        let line = self.line;
        let Some(eq_pos) = self.find_top_level_assignment() else {
            return Ok(None);
        };
        let text = self.input[self.pos..eq_pos].trim();
        // A leading `[`/`(` would be a destructuring pattern (already tried above) or a call, not a
        // plain assignment target, so those still disqualify. `{` is allowed: a target may be a
        // dynamic key built from an interpolation, e.g. `{foo}_b = 2`.
        if text.is_empty() || text.contains('(') || text.contains('[') {
            return Ok(None);
        }
        self.pos = eq_pos;
        self.expect_char('=')?;
        let targets = Self::split_key_list(text)
            .iter()
            .map(|part| parse_target_key(part))
            .collect::<Result<Vec<_>>>()?;
        self.line = line;
        Ok(Some(targets))
    }

    fn starts_value_block(&self) -> bool {
        self.is_proc_start() || self.starts_keyword("loop") || self.starts_keyword("atom")
    }

    /// `return(value)`: writes `value` to what the enclosing block returns to. It does not end the
    /// block; a later `return` writes again.
    fn parse_return(&mut self) -> Result<Task> {
        let line = self.line;
        self.expect_keyword("return")?;
        self.skip_inline_ws_and_comments();
        self.expect_char('(')?;
        let expr = self.parse_expr(BareStop::Arg)?;
        self.skip_ws_and_comments();
        self.expect_char(')')?;
        let target = match self.returns.last() {
            Some(ReturnTo::Key(key)) => key.clone(),
            Some(ReturnTo::ScopedProc) => {
                return Err(anyhow!(
                    "line {line}: a scoped proc sets the keys it names, so 'return(…)' has nothing to set here"
                ));
            }
            Some(ReturnTo::Nothing) | None => {
                return Err(anyhow!(
                    "line {line}: 'return(…)' sets the value of the block it is written in, but this \
                     block's value is not used; write it directly in 'name = {{ … }}' or a function body"
                ));
            }
        };
        self.lower_assignment(vec![target], line, expr)
    }

    /// `name[i][j] = value` sets an element of a list or object held in `name`; `= ~` removes it.
    fn try_parse_index_assignment(&mut self) -> Result<Option<Task>> {
        let checkpoint = (self.pos, self.line, self.temp_counter);
        let line = self.line;
        if !self.peek_char().is_some_and(is_ident_start) {
            return Ok(None);
        }
        let name = self.scan_identifier();
        let mut path = Vec::new();
        while self.consume_char('[') {
            self.skip_ws_and_comments();
            let Ok(index) = self.parse_expr(BareStop::Index).and_then(expr_to_value) else {
                (self.pos, self.line, self.temp_counter) = checkpoint;
                return Ok(None);
            };
            self.skip_ws_and_comments();
            if !self.consume_char(']') {
                (self.pos, self.line, self.temp_counter) = checkpoint;
                return Ok(None);
            }
            path.push(index);
        }
        self.skip_inline_ws_and_comments();
        if path.is_empty() || !self.consume_char('=') || matches!(self.peek_char(), Some('=' | '@')) {
            (self.pos, self.line, self.temp_counter) = checkpoint;
            return Ok(None);
        }
        self.skip_inline_ws_and_comments();
        let mut fields = vec![
            ("current".to_string(), insert_ref_value(&name)),
            ("path".to_string(), Value::Array(path)),
            ("output_name".to_string(), Value::String(name)),
        ];
        if self.peek_char() == Some('~') && {
            self.next_char();
            let end = self.at_statement_end() || self.peek_char().is_some_and(char::is_whitespace);
            if !end {
                self.pos -= 1;
            }
            end
        } {
            fields.push(("delete".to_string(), Value::Bool(true)));
            return Ok(Some(task_obj("set_index", line, fields)));
        }
        let expr = self.parse_expr(BareStop::Statement)?;
        let (mut prelude, value) = self.lower_expr_to_runtime_value(expr)?;
        fields.push(("value".to_string(), value));
        prelude.push(task_obj("set_index", line, fields));
        Ok(Some(if prelude.len() == 1 { prelude.pop().expect("one task") } else { lowered_proc_task(line, prelude) }))
    }

    /// A destructuring assignment binds the structure of a single produced value to several insert
    /// keys at once: `[foo, bar] = f()` or `(content = c, tool_calls = t) = chat(...)`. It is
    /// distinguished from a list/object value used as a match subject purely by the trailing `=`
    /// (vs `?(`), so we parse the pattern speculatively and rewind if no `=` follows.
    fn try_parse_destructure_assignment(&mut self) -> Result<Option<Task>> {
        if !matches!(self.peek_char(), Some('[' | '(')) {
            return Ok(None);
        }
        let checkpoint = (self.pos, self.line);
        let pattern = match self.parse_destructure_pattern() {
            Ok(p) => p,
            // A bracketed pattern followed by `=` is meant as a destructuring, so its error is the
            // one to report; anything else is some other statement starting with `[`/`(`.
            Err(e) if self.bracketed_then_assigned(checkpoint.0) => return Err(e),
            Err(_) => {
                self.pos = checkpoint.0;
                self.line = checkpoint.1;
                return Ok(None);
            }
        };
        self.skip_inline_ws_and_comments();
        if !self.consume_char('=') {
            self.pos = checkpoint.0;
            self.line = checkpoint.1;
            return Ok(None);
        }
        let line = self.line;
        let expr = self.parse_expr(BareStop::Statement)?;
        Ok(Some(self.lower_destructure_assignment(pattern, line, expr)?))
    }

    /// Whether the bracket opening at `start` closes, by depth, and is followed on its line by a
    /// lone `=` (an assignment, not `==`).
    fn bracketed_then_assigned(&self, start: usize) -> bool {
        let mut depth = 0i32;
        let mut quote: Option<char> = None;
        for (i, ch) in self.input[start..].char_indices() {
            match (quote, ch) {
                (Some(q), c) if c == q => quote = None,
                (Some(_), _) => {}
                (None, '\'' | '"') => quote = Some(ch),
                (None, '[' | '(') => depth += 1,
                (None, ']' | ')') => {
                    depth -= 1;
                    if depth == 0 {
                        let after = self.input[start + i + 1..].trim_start_matches([' ', '\t']);
                        return after.starts_with('=') && !after.starts_with("==");
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// `[ elem* ]`, `( key = pattern )*`, or a bare leaf key. Leaves encode as `{"__bind__": key}`,
    /// lists as `{"__list__": [..]}`, objects as `{"__obj__": {..}}`. A `++` list element is
    /// `{"__rest__": true}` (discards the spanned elements); a `++` object entry is the key
    /// `common::OBJECT_PATTERN_REST` (allows further keys). Without `++` both match exactly.
    fn parse_destructure_pattern(&mut self) -> Result<Value> {
        self.skip_ws_and_comments();
        match self.peek_char() {
            Some('[') => self.parse_destructure_list(),
            Some('(') => self.parse_destructure_object(),
            _ => {
                let key = self.parse_destructure_key()?;
                Ok(json!({ "__bind__": key }))
            }
        }
    }

    fn parse_destructure_list(&mut self) -> Result<Value> {
        self.expect_char('[')?;
        let mut elems = Vec::new();
        let mut rest_seen = false;
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(']') {
                break;
            }
            // `++` spans any number of elements and keeps none; destructuring binds names, it
            // captures nothing.
            if self.input[self.pos..].starts_with("++") {
                self.next_char();
                self.next_char();
                if rest_seen {
                    return Err(self.error("a destructuring list allows at most one '++'"));
                }
                rest_seen = true;
                elems.push(json!({ "__rest__": true }));
            } else {
                elems.push(self.parse_destructure_pattern()?);
            }
            self.skip_ws_and_comments();
            let _ = self.consume_char(',');
        }
        Ok(json!({ "__list__": elems }))
    }

    fn parse_destructure_object(&mut self) -> Result<Value> {
        self.expect_char('(')?;
        let mut fields = Map::new();
        loop {
            self.skip_ws_and_comments();
            if self.consume_char(')') {
                break;
            }
            // `++` lets the object have keys beyond the ones named.
            let rest = &self.input[self.pos..];
            if rest.starts_with("++") && rest[2..].chars().next().is_none_or(|c| c.is_whitespace() || matches!(c, ')' | ',')) {
                self.next_char();
                self.next_char();
                if fields.insert(crate::common::OBJECT_PATTERN_REST.to_string(), Value::Bool(true)).is_some() {
                    return Err(self.error("a destructuring object allows at most one '++'"));
                }
                self.skip_ws_and_comments();
                let _ = self.consume_char(',');
                continue;
            }
            let key = self.parse_destructure_key()?;
            self.skip_ws_and_comments();
            self.expect_char('=')?;
            let pattern = self.parse_destructure_pattern()?;
            if fields.insert(key.clone(), pattern).is_some() {
                return Err(self.error(&format!("duplicate key '{key}' in destructuring pattern")));
            }
            self.skip_ws_and_comments();
            let _ = self.consume_char(',');
        }
        Ok(json!({ "__obj__": fields }))
    }

    fn parse_destructure_key(&mut self) -> Result<String> {
        self.skip_ws_and_comments();
        let start = self.pos;
        while let Some(ch) = self.peek_char() {
            if ch.is_whitespace() || matches!(ch, ',' | ')' | ']' | '=' | '[' | '(') {
                break;
            }
            self.next_char();
        }
        let raw = self.input[start..self.pos].trim();
        if raw.is_empty() {
            return Err(self.error("expected an insert key name in destructuring pattern"));
        }
        if matches!(raw, "*" | "**") {
            return Err(self.error(&format!("'{raw}' is not a key name; skip elements with '+' or '++'")));
        }
        parse_target_key(raw)
    }

    fn lower_destructure_assignment(
        &mut self,
        pattern: Value,
        line: i64,
        expr: ParsedExpr,
    ) -> Result<Task> {
        // A hint recording where the value came from, so the analyzer can check the pattern
        // against a statically-known shape (a literal) before runtime. A command or function needs
        // no hint: it carries the pattern itself, and its own `cmd`/`function_name` says what shape
        // it produces.
        let mut hint: Option<(String, Value)> = None;
        let (prelude, source) = match expr {
            ParsedExpr::Call {
                name,
                args,
                positional,
                line,
            } => {
                // The left of an `=` grants write permission, so a command or function that
                // produces the value takes the pattern with it and writes those keys itself —
                // nothing is parked in a temporary to be unpacked afterwards. A proc already
                // writes several named outputs of its own, so it keeps the temporary.
                if is_builtin_command(&name) {
                    let mut task = lower_call_values(name, args, positional, line, None)?;
                    task.insert("pattern".to_string(), pattern);
                    return Ok(task);
                }
                if !args.is_empty() || self.is_function(&name) {
                    let mut task = call_function_task(None, name, args, line);
                    task.insert("pattern".to_string(), pattern);
                    return Ok(task);
                }
                let temp = self.synthetic_temp("destructure");
                let task = call_proc_task(vec![temp.clone()], name, positional, line)?;
                (vec![task], insert_ref_value(&temp))
            }
            ParsedExpr::Length { .. }
            | ParsedExpr::Block { .. }
            | ParsedExpr::Replacement { .. } => self.lower_expr_to_runtime_value(expr)?,
            ParsedExpr::Value(value) => {
                let temp = self.synthetic_temp("destructure");
                hint = Some(("source_literal".to_string(), value.clone()));
                (vec![assign_task(temp.clone(), value, line)], insert_ref_value(&temp))
            }
        };
        let mut fields = vec![
            ("source".to_string(), source),
            ("pattern".to_string(), pattern),
        ];
        if let Some(hint) = hint {
            fields.push(hint);
        }
        let mut out = prelude;
        out.push(task_obj("destructure", line, fields));
        Ok(lowered_proc_task(line, out))
    }

    fn find_top_level_assignment(&self) -> Option<usize> {
        let mut pos = self.pos;
        // Nesting inside `{}`/`[]`/`()` so an interpolation or index in a *dynamic* assignment target
        // (e.g. `{foo}_b = 2`) doesn't end the scan early: the `}` closing that interpolation must
        // not be mistaken for a closer of an enclosing scope. Only depth-0 tokens are structural.
        let mut depth: u32 = 0;
        while pos < self.input.len() {
            let ch = self.input[pos..].chars().next()?;
            match ch {
                '{' | '[' | '(' => depth += 1,
                '}' | ']' | ')' => {
                    if depth == 0 {
                        return None; // closes an enclosing scope, not part of this statement
                    }
                    depth -= 1;
                }
                '=' if depth == 0 => return Some(pos),
                '\n' | '&' | '|' | ':' if depth == 0 => return None,
                '\'' | '"' if depth == 0 => return None,
                _ => {}
            }
            pos += ch.len_utf8();
        }
        None
    }

    fn try_parse_arg_key(&mut self) -> Result<Option<String>> {
        let start = self.pos;
        let line = self.line;
        let mut pos = self.pos;
        while pos < self.input.len() {
            let ch = self.input[pos..].chars().next().unwrap();
            match ch {
                '=' => {
                    let key = parse_key_text_new(self.input[start..pos].trim())?;
                    self.pos = pos + 1;
                    return Ok(Some(key));
                }
                '\n' | ',' | ')' | ']' | '}' | ':' => break,
                ch if ch.is_whitespace() => {
                    let key_end = pos;
                    self.pos = pos;
                    self.skip_inline_ws_and_comments();
                    if self.consume_char('=') {
                        let key = parse_key_text_new(self.input[start..key_end].trim())?;
                        return Ok(Some(key));
                    }
                    break;
                }
                _ => pos += ch.len_utf8(),
            }
        }
        self.pos = start;
        self.line = line;
        Ok(None)
    }

    fn parse_key_until(&mut self, delimiter: char) -> Result<String> {
        self.skip_ws_and_comments();
        if matches!(self.peek_char(), Some('\'' | '"')) {
            let key = self.parse_string()?;
            self.skip_inline_ws_and_comments();
            return Ok(key);
        }
        let start = self.pos;
        while let Some(ch) = self.peek_char() {
            if ch == delimiter {
                break;
            }
            self.next_char();
        }
        parse_key_text_new(self.input[start..self.pos].trim())
    }

    fn parse_bare(&mut self, stop: BareStop) -> Result<Value> {
        let start = self.pos;
        while let Some(ch) = self.peek_char() {
            if self.starts_comment() {
                break;
            }
            if ch == '{' && !self.is_proc_start() {
                self.consume_interpolation_bare()?;
                continue;
            }
            if ch == '\\' {
                self.next_char();
                self.next_char();
                continue;
            }
            if ch == '@' && !self.in_pattern && self.is_replacement_start() {
                break;
            }
            // Brackets after the first character are text, kept whole: `options[1]`.
            if ch == '[' && self.pos > start {
                self.consume_brackets_bare()?;
                continue;
            }
            // Whitespace ends a bare value everywhere; each context adds the punctuation that
            // closes or separates what contains it. In a pattern, `|` and `&` are operators.
            let should_stop = ch.is_whitespace()
                || (self.in_pattern && matches!(ch, '|' | '&'))
                || match stop {
                    BareStop::Statement => matches!(ch, '&' | '|' | ')' | '}' | ']'),
                    BareStop::Arg => matches!(ch, ',' | ')' | ']' | '}'),
                    BareStop::List => matches!(ch, ',' | ']'),
                    BareStop::MatchPattern => matches!(ch, ':' | ')'),
                    BareStop::ReplacementValue => matches!(ch, ',' | ')'),
                    BareStop::Index => matches!(ch, ':' | ']'),
                };
            if should_stop {
                break;
            }
            self.next_char();
        }
        let raw = self.input[start..self.pos].trim();
        if raw.is_empty() {
            return Err(self.unexpected("a value"));
        }
        parse_scalar(raw, self.in_pattern).map_err(|e| self.error(&format!("{e:#}")))
    }

    fn consume_brackets_bare(&mut self) -> Result<()> {
        let open_line = self.line;
        let mut depth = 0;
        while let Some(ch) = self.peek_char() {
            match ch {
                '\\' => {
                    self.next_char();
                }
                '{' => {
                    self.consume_interpolation_bare()?;
                    continue;
                }
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        self.next_char();
                        return Ok(());
                    }
                }
                _ => {}
            }
            self.next_char();
        }
        Err(anyhow!("line {open_line}: a '[' is never closed"))
    }

    fn consume_interpolation_bare(&mut self) -> Result<()> {
        let open_line = self.line;
        let mut depth = 0;
        while let Some(ch) = self.next_char() {
            match ch {
                '\\' => {
                    self.next_char();
                }
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        Err(anyhow!("line {open_line}: a '{{' is never closed"))
    }

    fn parse_string(&mut self) -> Result<String> {
        let line = self.line;
        let (raw, consumed) = read_string_literal(&self.input[self.pos..], true)
            .map_err(|e| anyhow!("line {line}: {e}"))?;
        self.line += self.input[self.pos..self.pos + consumed].matches('\n').count() as i64;
        self.pos += consumed;
        crate::common::unescape_source(&raw, self.in_pattern).map_err(|e| anyhow!("line {line}: {e:#}"))
    }

    fn starts_call_named(&self, name: &str) -> bool {
        self.input[self.pos..].starts_with(name)
            && self.input[self.pos + name.len()..]
                .chars()
                .next()
                .is_some_and(|ch| ch == '(' || ch.is_whitespace())
    }

    fn synthetic_temp(&mut self, prefix: &str) -> String {
        self.temp_counter += 1;
        format!(
            "{}{prefix}_{}",
            crate::common::GENERATED_MARK,
            self.temp_counter
        )
    }

    fn at_end_after_ws(&mut self) -> Result<bool> {
        self.skip_ws_and_comments();
        Ok(self.eof())
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while matches!(self.peek_char(), Some(ch) if ch.is_whitespace()) {
                self.next_char();
            }
            if self.starts_comment() {
                while let Some(ch) = self.next_char() {
                    if ch == '\n' {
                        break;
                    }
                }
                continue;
            }
            break;
        }
    }

    fn skip_inline_ws_and_comments(&mut self) {
        while matches!(self.peek_char(), Some(' ' | '\t' | '\r')) {
            self.next_char();
        }
        // A `..` line comment runs to the end of the line. Stop *at* the terminating newline rather
        // than consuming it, so an "inline" skip stays on the current line — the newline still ends
        // the statement. (Consuming it let a trailing comment reach a following `{ … }` block and
        // attach it as a proc body, surfacing as the misleading "named proc definitions use
        // positional read keys" error.) Crossing blank/comment lines is the job of
        // `skip_ws_and_comments`, used between statements.
        if self.starts_comment() {
            while !matches!(self.peek_char(), None | Some('\n')) {
                self.next_char();
            }
        }
    }

    /// Errors if the cursor has not moved past `start`, which means the last statement consumed
    /// nothing — the next character is a stray closer (`}`/`)`) with no matching opener. This is
    /// the backstop that keeps a malformed program from looping forever instead of failing to parse.
    fn guard_progress(&self, start: usize) -> Result<()> {
        if self.pos == start {
            return Err(match self.peek_char() {
                Some(ch) => self.error(&format!("unexpected '{ch}'")),
                None => self.error("unexpected end of input"),
            });
        }
        Ok(())
    }

    fn starts_comment(&self) -> bool {
        crate::save::starts_comment_at(self.input, self.pos)
    }

    fn is_proc_start(&self) -> bool {
        if self.peek_char() != Some('{') {
            return false;
        }
        let Some(next) = self.peek_nth_char(1) else {
            return true;
        };
        if next.is_whitespace() || next == '}' {
            return true;
        }
        if next != '{' {
            // `{name}` — an ordinary interpolation.
            return false;
        }
        // `{{` is ambiguous, and all three readings occur in real programs:
        //   `{{ foo bar }}`            nested procs
        //   `loop{{tool_calls} ?(…)}`  a proc that opens on an interpolation
        //   `{{un}-{defined}}`         ONE interpolation whose key is computed
        // If the inner brace is itself a proc, so is the outer one.
        if self
            .peek_nth_char(2)
            .is_none_or(|ch| ch.is_whitespace() || ch == '}')
        {
            return true;
        }
        // The inner brace is an interpolation. The outer one is an interpolation too only when
        // everything up to its matching `}` is a key expression; anything else is a proc body.
        !self.brace_encloses_key_expression()
    }

    /// Whether the `{` at the cursor closes as a single interpolation whose body is a *key
    /// expression*: balanced, and carrying no whitespace outside its nested `{…}` groups. So
    /// `{{un}-{defined}}` qualifies, while `{{tool_calls} ?( … )}` does not — the space before `?(`
    /// puts statement syntax at the top level, which only a proc body can hold.
    fn brace_encloses_key_expression(&self) -> bool {
        let chars: Vec<char> = self.input[self.pos..].chars().collect();
        let Some(close) = source_matching_close(&chars, 0) else {
            return false;
        };
        let mut depth = 0usize;
        let mut i = 1;
        while i < close {
            let ch = chars[i];
            // An escaped `\{` / `\}` is a literal brace, not nesting.
            if ch == '\\' {
                i += 2;
                continue;
            }
            match ch {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ if ch.is_whitespace() && depth == 0 => return false,
                _ => {}
            }
            i += 1;
        }
        true
    }

    fn starts_keyword(&self, keyword: &str) -> bool {
        if !self.input[self.pos..].starts_with(keyword) {
            return false;
        }
        let before_ok = self.pos == 0
            || self.input[..self.pos]
                .chars()
                .next_back()
                .is_none_or(|ch| !is_ident_continue(ch));
        let after_ok = self.input[self.pos + keyword.len()..]
            .chars()
            .next()
            .is_none_or(|ch| !is_ident_continue(ch));
        before_ok && after_ok
    }

    fn expect_keyword(&mut self, keyword: &str) -> Result<()> {
        if !self.starts_keyword(keyword) {
            return Err(self.error(&format!("Expected keyword '{keyword}'")));
        }
        for _ in keyword.chars() {
            self.next_char();
        }
        Ok(())
    }

    fn scan_identifier(&mut self) -> String {
        let start = self.pos;
        self.next_char();
        while matches!(self.peek_char(), Some(ch) if is_ident_continue(ch)) {
            self.next_char();
        }
        self.input[start..self.pos].to_string()
    }

    fn expect_char(&mut self, expected: char) -> Result<()> {
        if self.consume_char(expected) {
            return Ok(());
        }
        Err(self.unexpected(&format!("'{expected}'")))
    }

    /// The error for whatever is at the cursor where `expected` belongs, naming the whole
    /// unexpected token up to whitespace.
    fn unexpected(&self, expected: &str) -> anyhow::Error {
        let token: String = self.input[self.pos..].chars().take_while(|c| !c.is_whitespace()).collect();
        if token.is_empty() {
            self.error(&format!("expected {expected}"))
        } else {
            self.error(&format!("unexpected '{token}', expected {expected}"))
        }
    }

    fn consume_char(&mut self, expected: char) -> bool {
        if self.peek_char() == Some(expected) {
            self.next_char();
            true
        } else {
            false
        }
    }

    fn consume_parallel_operator(&mut self) -> Option<&'static str> {
        // The one-sided race digraphs `|&`/`&|` must be tried before the single-char operators, and
        // their two characters must be adjacent (no whitespace between), so `a & | b` stays a plain
        // `&` followed by a parse error rather than silently becoming a one-sided race.
        match (self.peek_char(), self.peek_nth_char(1)) {
            (Some('|'), Some('&')) => {
                self.next_char();
                self.next_char();
                Some("parallel_one_sided_lr")
            }
            (Some('&'), Some('|')) => {
                self.next_char();
                self.next_char();
                Some("parallel_one_sided_rl")
            }
            (Some('&'), _) => {
                self.next_char();
                Some("parallel_wait")
            }
            (Some('|'), _) => {
                self.next_char();
                Some("parallel_race")
            }
            _ => None,
        }
    }

    fn peek_char(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn peek_nth_char(&self, n: usize) -> Option<char> {
        self.input[self.pos..].chars().nth(n)
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
        }
        Some(ch)
    }

    fn eof(&self) -> bool {
        self.pos >= self.input.len()
    }

    fn error(&self, message: &str) -> anyhow::Error {
        anyhow!("line {}: {message}", self.line)
    }

    /// Ensures a parse error names a source line. If the error already starts with `line N:` (set
    /// by `self.error` or a site that knows a more precise line) it is left untouched; otherwise
    /// `line` is prepended. The single place that guarantees no bare, line-less parse error
    /// reaches the user.
    fn attach_line<T>(&self, line: i64, result: Result<T>) -> Result<T> {
        result.map_err(|err| {
            if err.to_string().starts_with("line ") {
                err
            } else {
                anyhow!("line {line}: {err}")
            }
        })
    }
}

#[derive(Clone, Copy)]
enum BareStop {
    Statement,
    Arg,
    List,
    MatchPattern,
    ReplacementValue,
    Index,
}

#[derive(Clone, Copy, Default)]
struct ProcMode {
    looping: bool,
    atom: bool,
}

fn lower_call_values(
    name: String,
    args: Vec<(String, Value)>,
    positional: Vec<Value>,
    line: i64,
    output_name: Option<String>,
) -> Result<Task> {
    if matches!(
        name.as_str(),
        "proc" | "parallel_wait" | "parallel_race" | "parallel_one_sided"
    ) {
        return Err(anyhow!(
            "line {line}: '{name}' is internal; use procs with '&' or '|'"
        ));
    }
    if !is_builtin_command(&name) {
        return Err(anyhow!("line {line}: unknown command or function '{name}'"));
    }
    let args = apply_builtin_positional_args(&name, args, positional, line)?;
    let mut map = Map::new();
    map.insert("cmd".to_string(), Value::String(name));
    map.insert("line".to_string(), Value::Number(Number::from(line)));
    if let Some(output_name) = output_name {
        map.insert("output_name".to_string(), Value::String(output_name));
    }
    for (key, value) in args {
        if key == "output_name" && map.contains_key("output_name") {
            return Err(anyhow!(
                "output_name specified both by assignment target and function argument"
            ));
        }
        if map.contains_key(&key) {
            return Err(anyhow!("Duplicate argument '{key}'"));
        }
        map.insert(key, value);
    }
    Ok(map)
}

fn map_builtin_positional_args(
    name: &str,
    args: Vec<(String, Value)>,
    positional: Vec<Value>,
    line: i64,
) -> Result<(Vec<(String, Value)>, Vec<Value>)> {
    if !is_builtin_command(name) {
        return Ok((args, positional));
    }
    // Only here are the user's own arguments still distinguishable from the `name` this inserts.
    if unnamed_arg_command(name) && args.iter().any(|(key, _)| key == "name") {
        return Err(anyhow!(
            "line {line}: '{name}' takes its key as a single unnamed argument — write \
             '{name}(key)', not '{name}(name = key)'"
        ));
    }
    Ok((
        apply_builtin_positional_args(name, args, positional, line)?,
        Vec::new(),
    ))
}

/// Message for a bare value sitting on its own as a statement — most often a command written
/// without parentheses (`print "hi"` parses `print` as a bare string, then the literal as another
/// bare statement). Silently dropping these used to hide real mistakes — including interpolations
/// that were never definedness-checked — so they are now a parse error.
fn bare_statement_error(value: &Value) -> String {
    format!("'{}' is not a statement", crate::interp::value_to_string(value))
}

/// A function takes named arguments only (`f(x = 1)`); `positional` is what was given without a name.
fn function_takes_named_args(name: &str, positional: &[Value], line: i64) -> Result<()> {
    if positional.is_empty() {
        return Ok(());
    }
    let listed = positional
        .iter()
        .map(|v| match v {
            Value::String(s) => format!("'{s}'"),
            _ => "a value".to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ");
    let noun = if positional.len() == 1 { "has" } else { "have" };
    Err(anyhow!(
        "line {line}: function '{name}' takes named arguments, as in {name}(param = value); {listed} {noun} no argument name"
    ))
}

/// The error for values given to `name` without an argument name. Most often an unquoted value
/// with a space in it, which ends at the space (`text = hello world` passes `world` on its own),
/// so when the values follow a named argument the message shows that argument quoted.
fn unnamed_value_message(name: &str, before: Option<(String, String)>, values: &[String]) -> String {
    let quoted = |v: &String| if v.starts_with(['\'', '"']) { v.clone() } else { format!("'{v}'") };
    let listed = values.iter().map(quoted).collect::<Vec<_>>().join(" ");
    let (noun, verb) = if values.len() == 1 { ("has", "this continues") } else { ("have", "these continue") };
    match before {
        Some((key, value))
            if !value.contains(['\'', '\n']) && !values.iter().any(|v| v.contains(['\'', '"'])) =>
        {
            format!(
            "{listed} in '{name}(...)' {noun} no argument name. An unquoted value ends at whitespace; \
             if {verb} '{key} = {value}', quote the whole value: {key} = '{value} {}'",
            values.join(" ")
            )
        }
        _ => format!("'{name}' takes named arguments; {listed} {noun} no argument name"),
    }
}

/// The four special forms. Each takes an insert key as one unnamed argument (`goto(@start)`), and
/// naming it is an error: they are syntax, not ordinary commands.
fn unnamed_arg_command(name: &str) -> bool {
    matches!(name, "label" | "goto" | "await_insert" | "await_empty")
}

fn apply_builtin_positional_args(
    name: &str,
    mut args: Vec<(String, Value)>,
    positional: Vec<Value>,
    line: i64,
) -> Result<Vec<(String, Value)>> {
    if positional.is_empty() {
        return Ok(args);
    }
    if unnamed_arg_command(name) {
        if positional.len() != 1 {
            return Err(anyhow!(
                "line {line}: '{name}' takes exactly one unnamed argument, e.g. '{name}(key)'"
            ));
        }
        args.push((
            "name".to_string(),
            positional.into_iter().next().expect("one positional"),
        ));
        return Ok(args);
    }
    Err(anyhow!(
        "line {line}: '{name}' takes named arguments; give each one a name"
    ))
}

fn is_builtin_command(name: &str) -> bool {
    name == crate::common::INPUT_CMD || matches!(
        name,
        "print"
            | "clear"
            | "sleep"
            | "unescape"
            | "write"
            | "show_inserts"
            | "random_choice"
            | "shuffle"
            | "list_join"
            | "text_split"
            | "strip"
            | "range"
            | "list_concat"
            | "list_append"
            | "list_remove"
            | "list_index"
            | "list_slice"
            | "user_input"
            | "user_edit"
            | "user_choice"
            | "await_insert"
            | "await_empty"
            | "label"
            | "goto"
            | "delete"
            | "delete_except"
            | "math"
            | "chat"
            | "speak"
            | "shell"
            | "open"
    )
}

/// A block holding a statement together with the preludes its arguments had to be lowered into, so
/// the enclosing scope sees one child per statement. `lowered` marks it as standing for that
/// statement rather than being a block the author wrote.
fn lowered_proc_task(line: i64, tasks: Vec<Task>) -> Task {
    let mut task = proc_task(line, tasks);
    task.insert("lowered".to_string(), Value::Bool(true));
    task
}

fn proc_task(line: i64, tasks: Vec<Task>) -> Task {
    task_obj(
        "proc",
        line,
        vec![(
            "tasks".to_string(),
            Value::Array(tasks.into_iter().map(task_value).collect()),
        )],
    )
}

/// A statement that runs nothing: a `define`, a named proc's body being registered, or a branch left
/// empty before its closing bracket.
/// It is kept in the order so the statements around it keep their positions, but it is named apart
/// from the blocks the author wrote, so adding a definition does not renumber them.
fn declaration_task(line: i64) -> Task {
    let mut task = empty_proc_task(line);
    task.insert(
        "path_kind".to_string(),
        Value::String("declaration".to_string()),
    );
    task
}

fn empty_proc_task(line: i64) -> Task {
    proc_task(line, Vec::new())
}

fn replacement_task(line: i64, item: Value, output_name: String, maps: Vec<Value>, repeat: bool) -> Task {
    task_obj(
        "replace",
        line,
        vec![
            ("item".to_string(), item),
            ("output_name".to_string(), Value::String(output_name)),
            ("maps".to_string(), Value::Array(maps)),
            ("repeat".to_string(), Value::Bool(repeat)),
        ],
    )
}

/// A pattern operator over `terms`, or the one term itself.
fn pattern_node(op: &str, mut terms: Vec<Value>) -> Value {
    if terms.len() == 1 {
        return terms.pop().expect("one term");
    }
    let mut node = Map::new();
    node.insert(op.to_string(), Value::Array(terms));
    Value::Object(node)
}

fn rule_value(pattern: Value, value: Value) -> Value {
    let mut rule = Map::new();
    rule.insert("pattern".to_string(), pattern);
    rule.insert("value".to_string(), value);
    Value::Object(rule)
}

fn case_value(pattern: Value, tasks: Vec<Task>) -> Value {
    let mut case = Map::new();
    case.insert("pattern".to_string(), pattern);
    case.insert("tasks".to_string(), Value::Array(tasks.into_iter().map(task_value).collect()));
    Value::Object(case)
}

/// The call `< prompt` or `left < prompt` stands for: `user_input`, `user_choice` for a list
/// literal on the left, `user_input` with a default for literal text on the left, and for anything
/// else (`{options}`, a call) the runtime-decided `INPUT_CMD`.
fn input_call(left: Option<ParsedExpr>, prompt: Value, line: i64) -> Result<ParsedExpr> {
    let call = |name: &str, args: Vec<(&str, Value)>| ParsedExpr::Call {
        name: name.to_string(),
        args: args.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        positional: Vec::new(),
        line,
    };
    Ok(match left {
        None => call("user_input", vec![("prompt", prompt)]),
        Some(ParsedExpr::Value(list @ Value::Array(_))) => call("user_choice", vec![("list", list), ("description", prompt)]),
        Some(ParsedExpr::Value(Value::String(text))) if crate::interp::get_simple_insertkey(&text).is_none() => {
            call("user_input", vec![("prompt", prompt), ("default", Value::String(text))])
        }
        Some(left) => call(crate::common::INPUT_CMD, vec![("left", expr_to_value(left)?), ("prompt", prompt)]),
    })
}

fn math_call(source: String, line: i64) -> ParsedExpr {
    ParsedExpr::Call {
        name: "math".to_string(),
        args: vec![("expression".to_string(), Value::String(source))],
        positional: Vec::new(),
        line,
    }
}

fn declared_proc_task(
    line: i64,
    tasks: Vec<Task>,
    read_keys: Vec<String>,
    write_keys: Vec<String>,
    atom: bool,
    looping: bool,
    scoped: bool,
) -> Task {
    task_obj(
        "declared_proc",
        line,
        vec![
            (
                "tasks".to_string(),
                Value::Array(tasks.into_iter().map(task_value).collect()),
            ),
            (
                "read_keys".to_string(),
                Value::Array(read_keys.into_iter().map(Value::String).collect()),
            ),
            (
                "write_keys".to_string(),
                Value::Array(write_keys.into_iter().map(Value::String).collect()),
            ),
            ("atom".to_string(), Value::Bool(atom)),
            ("loop".to_string(), Value::Bool(looping)),
            ("scoped".to_string(), Value::Bool(scoped)),
        ],
    )
}

fn scoped_proc_task(
    line: i64,
    tasks: Vec<Task>,
    read_keys: Vec<String>,
    write_keys: Vec<String>,
    atom: bool,
    looping: bool,
) -> Task {
    declared_proc_task(line, tasks, read_keys, write_keys, atom, looping, true)
}

fn call_proc_task(
    outputs: Vec<String>,
    name: String,
    positional: Vec<Value>,
    line: i64,
) -> Result<Task> {
    let inputs = positional_values_to_keys(&positional, line)?;
    Ok(task_obj(
        "call_proc",
        line,
        vec![
            ("proc_name".to_string(), Value::String(name)),
            (
                "inputs".to_string(),
                Value::Array(inputs.into_iter().map(Value::String).collect()),
            ),
            (
                "outputs".to_string(),
                Value::Array(outputs.into_iter().map(Value::String).collect()),
            ),
        ],
    ))
}

fn call_function_task(
    output_name: Option<String>,
    name: String,
    args: Vec<(String, Value)>,
    line: i64,
) -> Task {
    let mut arg_map = Map::new();
    for (key, value) in args {
        arg_map.insert(key, value);
    }
    let mut fields = vec![
        ("function_name".to_string(), Value::String(name)),
        ("args".to_string(), Value::Object(arg_map)),
    ];
    if let Some(output_name) = output_name {
        fields.push(("output_name".to_string(), Value::String(output_name)));
    }
    task_obj("call_function", line, fields)
}

fn positional_values_to_keys(values: &[Value], line: i64) -> Result<Vec<String>> {
    values
        .iter()
        .map(|value| match value {
            Value::String(s) if is_plain_key(s) => Ok(s.clone()),
            other => Err(anyhow!(
                "line {line}: named proc positional arguments must be plain insert keys, got {}",
                value_to_pattern(other.clone())
            )),
        })
        .collect()
}

fn insert_ref_value(name: &str) -> Value {
    Value::String(format!("{{{name}}}"))
}

fn is_plain_key(s: &str) -> bool {
    !s.is_empty()
        && !s.contains('{')
        && !s.contains('}')
        && !s.contains(',')
        && !s.contains('[')
        && !s.contains(']')
        && !s.contains('(')
        && !s.contains(')')
}

fn assign_task(output_name: String, item: Value, line: i64) -> Task {
    let mut task = Map::new();
    task.insert("assign".to_string(), Value::Bool(true));
    task.insert("line".to_string(), Value::Number(Number::from(line)));
    task.insert("output_name".to_string(), Value::String(output_name));
    task.insert("item".to_string(), item);
    task
}

fn task_obj(cmd: &str, line: i64, fields: Vec<(String, Value)>) -> Task {
    let mut task = Map::new();
    task.insert("cmd".to_string(), Value::String(cmd.to_string()));
    task.insert("line".to_string(), Value::Number(Number::from(line)));
    for (key, value) in fields {
        task.insert(key, value);
    }
    task
}

fn task_value(task: Task) -> Value {
    Value::Object(task)
}

/// The two one-sided race operators returned by [`Parser::consume_parallel_operator`]: `|&` (racer
/// on the left, `_lr`) and `&|` (racer on the right, `_rl`). Distinct ids so a mixed run like
/// `a |& b &| c` nests on the operator change instead of flattening.
fn is_one_sided(op: &str) -> bool {
    matches!(op, "parallel_one_sided_lr" | "parallel_one_sided_rl")
}

fn operator_symbol(op: &str) -> &'static str {
    match op {
        "parallel_one_sided_rl" => "&|",
        _ => "|&",
    }
}

/// Builds the construct task for a parallel run. `&`/`|` map straight to their cmd. The one-sided
/// operators collapse to a single `parallel_one_sided` cmd carrying a `racer` index (0 = left for
/// `|&`, 1 = right for `&|`) — the branch whose completion ends the group and cancels the other.
fn build_parallel_task(op: &str, line: i64, tasks: Vec<Value>) -> Task {
    if is_one_sided(op) {
        let racer = if op == "parallel_one_sided_lr" { 0 } else { 1 };
        return task_obj(
            "parallel_one_sided",
            line,
            vec![
                ("tasks".to_string(), Value::Array(tasks)),
                ("racer".to_string(), Value::Number(Number::from(racer))),
            ],
        );
    }
    task_obj(op, line, vec![("tasks".to_string(), Value::Array(tasks))])
}

fn expr_to_value(expr: ParsedExpr) -> Result<Value> {
    match expr {
        ParsedExpr::Value(value) => Ok(value),
        // A call in value position is a builtin or a user function, as in statement position.
        ParsedExpr::Call {
            name,
            args,
            positional,
            line,
        } if is_builtin_command(&name) => Ok(embedded_expr(lower_call_values(
            name, args, positional, line, None,
        )?)),
        ParsedExpr::Call {
            name,
            args,
            positional,
            line,
        } => {
            function_takes_named_args(&name, &positional, line)?;
            Ok(embedded_expr(call_function_task(None, name, args, line)))
        }
        // A suffix expression in value position (an object's value, a call argument, a list
        // element) lowers to the same task it would as a statement, minus the `output_name`, and
        // carries `__expr` so the runtime knows to evaluate it in place and substitute the result.
        // This is what makes `( show = {blind} @( true: false false: true ) )` mean the same
        // thing there as it does after an `=`.
        ParsedExpr::Length { name, line } => Ok(embedded_expr(task_obj(
            "math",
            line,
            vec![(
                "expression".to_string(),
                Value::String(format!("length({name})")),
            )],
        ))),
        ParsedExpr::Block { task, .. } => Ok(embedded_expr(task)),
        ParsedExpr::Replacement { item, maps, repeat, line } => {
            let item = expr_to_value(*item)?;
            let mut task = replacement_task(line, item, String::new(), maps, repeat);
            task.remove("output_name");
            Ok(embedded_expr(task))
        }
    }
}

/// Marks a lowered task as an expression to be evaluated where it sits, rather than as a statement.
fn embedded_expr(mut task: Task) -> Value {
    task.insert("__expr".to_string(), Value::Bool(true));
    Value::Object(task)
}

/// Flattens a parsed value to a string. Used for replacement-map keys (which are always
/// string wildcards) and diagnostics. Match patterns keep their full structure instead.
fn value_to_pattern(value: Value) -> String {
    match value {
        Value::String(s) => s,
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// A key on the left of `=`: `+` discards what is assigned there, as `+` matches without capturing.
fn parse_target_key(key: &str) -> Result<String> {
    if key == "+" {
        return Ok(crate::common::DISCARD.to_string());
    }
    parse_key_text_new(key)
}

fn parse_key_text_new(key: &str) -> Result<String> {
    if key.is_empty() {
        Err(anyhow!("Expected key"))
    } else if (key.starts_with('"') && key.ends_with('"'))
        || (key.starts_with('\'') && key.ends_with('\''))
    {
        crate::common::unescape_source(&key[1..key.len() - 1], false)
    } else {
        crate::common::unescape_source(key, false)
    }
}

/// A bare value: always a string (`true`, `41` and `3.14` are text), its escapes resolved.
fn parse_scalar(raw: &str, in_pattern: bool) -> Result<Value> {
    Ok(Value::String(crate::common::unescape_source(raw, in_pattern)?))
}


fn dedent_triple_string(mut text: String) -> String {
    if let Some(stripped) = text.strip_prefix('\n') {
        text = stripped.to_string();
    }
    let mut lines = text.lines().map(str::to_string).collect::<Vec<_>>();
    if lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let min_indent = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.chars()
                .take_while(|ch| *ch == ' ' || *ch == '\t')
                .count()
        })
        .min()
        .unwrap_or(0);
    lines
        .into_iter()
        .map(|line| {
            if line.trim().is_empty() {
                String::new()
            } else {
                line.chars().skip(min_indent).collect()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The index of the `}` closing the `{` at `open` in source text, where `\\` escapes the next
/// character.
fn source_matching_close(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Reads the string literal at the start of `rest` (its opening quote included), returning its body
/// with escapes still written (`\\x`) and the bytes consumed. A tripled body (`"""…"""`) is
/// dedented. With `interpolations`, a quote inside a `{…}` belongs to the expression there, so a
/// single-quoted literal ends only at a quote outside every brace; an escaped `\\{`/`\\}` is not a
/// brace.
fn read_string_literal(rest: &str, interpolations: bool) -> std::result::Result<(String, usize), String> {
    let quote = rest.chars().next().ok_or("expected a string")?;
    let triple = rest[1..].starts_with(&format!("{quote}{quote}"));
    let start = if triple { 3 } else { 1 };
    let close = if triple { format!("{quote}{quote}{quote}") } else { quote.to_string() };
    let mut raw = String::new();
    let mut depth = 0usize;
    let mut chars = rest[start..].char_indices();
    while let Some((i, c)) = chars.next() {
        if depth == 0 && rest[start + i..].starts_with(&close) {
            let consumed = start + i + close.len();
            return Ok((if triple { dedent_triple_string(raw) } else { raw }, consumed));
        }
        raw.push(c);
        match c {
            // An escape takes the next character with it, so `\\"` cannot end the string.
            '\\' => {
                if let Some((_, next)) = chars.next() {
                    raw.push(next);
                }
            }
            '{' if interpolations && !triple => depth += 1,
            '}' if interpolations && !triple => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Err(if depth > 0 {
        "a string has a '{' that is never closed; for a literal brace write '\\{'".to_string()
    } else {
        "a string is never closed".to_string()
    })
}

fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch == '.' || ch.is_ascii_alphabetic()
}

fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch == '.' || ch.is_ascii_alphanumeric()
}

#[cfg(test)]
mod tests {
    /// An insert value reads as the program would read it, one-line objects included, and only a
    /// literal is one.
    #[test]
    fn insert_values_read_as_program_literals() {
        assert_eq!(
            parse_insert_value("(foo=bar whitespace='is quoted' xs=[a b])").unwrap(),
            json!({"foo": "bar", "whitespace": "is quoted", "xs": ["a", "b"]})
        );
        for raw in ["f()", "[a f()]", "[{xs}...]", "a b"] {
            assert!(parse_insert_value(raw).is_err(), "{raw}");
        }
    }

    /// Every value `common::is_bare_value` lets through reads back unchanged, written bare, wherever
    /// a printed or saved value can land: a list element, an object value or key, an assignment, in
    /// a program and as an insert value.
    #[test]
    fn bare_values_round_trip_in_every_context() {
        fn program_value(src: &str) -> Option<Value> {
            let program = NewParser::new(src).parse_program().ok()?;
            program
                .order
                .iter()
                .find(|t| t.get("output_name").and_then(Value::as_str) == Some("x"))
                .and_then(|t| t.get("item").cloned())
        }
        let mut samples: Vec<String> = Vec::new();
        for c in (33u8..127).map(char::from).chain(['é', '→']) {
            samples.extend([c.to_string(), format!("{c}ab"), format!("a{c}b"), format!("ab{c}")]);
        }
        samples.extend(["1.66", "-0.5", "my/file.txt", "a..b", "**", "*", "~", "a@b", "x!1y"].map(String::from));
        for s in samples.iter().filter(|s| crate::common::is_bare_value(s)) {
            let contexts = [
                (program_value(&format!("x = [{s}]")), json!([s])),
                (program_value(&format!("x = (k={s})")), json!({"k": s})),
                (program_value(&format!("x = ({s}=v)")), json!({s.as_str(): "v"})),
                (program_value(&format!("x = {s}")), json!(s)),
                (parse_insert_value(&format!("[{s}]")).ok(), json!([s])),
                (parse_insert_value(&format!("(k={s})")).ok(), json!({"k": s})),
                (parse_insert_value(&format!("({s}=v)")).ok(), json!({s.as_str(): "v"})),
                (parse_insert_value(s).ok(), json!(s)),
            ];
            for (i, (got, want)) in contexts.into_iter().enumerate() {
                assert_eq!(got.as_ref(), Some(&want), "{s:?} bare does not read back in context {i}");
            }
        }
    }

    use super::*;

    #[test]
    fn print_and_input_markers_lower_to_the_commands() {
        let program = NewParser::new(
            "> 'hello world'\nname =< 'Name?'\nc = [Yes No] < \"Agree?\"\nl = english < 'Language?'\no = [a]\nd = {o} < 'Pick:'\ns = <summary>",
        )
        .parse_program()
        .expect("parse");
        let tasks = flatten_tasks(&program.order);
        let find = |out: &str| tasks.iter().find(|t| t.get("output_name").and_then(Value::as_str) == Some(out)).cloned().expect(out);
        assert_eq!(program.order[0]["cmd"], "print");
        assert_eq!(program.order[0]["text"], "hello world");
        assert_eq!(find("name")["cmd"], "user_input");
        assert_eq!(find("c")["cmd"], "user_choice");
        assert_eq!(find("c")["description"], "Agree?");
        assert_eq!((find("l")["cmd"].clone(), find("l")["default"].clone()), (json!("user_input"), json!("english")));
        assert_eq!(find("d")["cmd"], crate::common::INPUT_CMD);
        assert_eq!(find("s")["item"], "<summary>");
    }

    #[test]
    fn parses_hello_world_shape() {
        let mut parser = NewParser::new("print(text = 'Hello, world!')\nsave_states()");

        let program = parser.parse_program().expect("parse");

        assert_eq!(
            program.default_state["order_index"],
            Value::Number(1.into())
        );
        assert_eq!(program.order[0]["cmd"], "print");
        assert_eq!(program.order[0]["text"], "Hello, world!");
    }

    #[test]
    fn assignment_target_may_be_a_dynamic_interpolated_key() {
        // `{foo}_b = 2` assigns to a dynamic key built from an interpolation — it must parse the same
        // as the quoted form `"{foo}_b" = 2` (the target's `{...}` must not abort assignment
        // detection). The stored output_name is the un-interpolated template; it resolves at runtime.
        let program = NewParser::new("foo = a\n{foo}_b = 2")
            .parse_program()
            .expect("dynamic assignment target should parse");
        let assign = &program.order[1];
        assert_eq!(assign["output_name"], "{foo}_b", "got: {assign:?}");
        assert_eq!(assign["item"], "2");
    }

    #[test]
    fn match_on_assignment_rhs_gives_match_specific_error() {
        // A match can't be assigned (it runs tasks, it doesn't yield a value). The assignment
        // consumes the subject and orphans the `?(`; the error must name the match, not fall back
        // to the generic "bare value / store a value with 'name = ...'" message (misleading, since
        // the user already wrote `name = ...`).
        for src in [
            "x = {first} ?( 'turbo' : 'true' )",
            "[1,2] = {first} ?( 'a':'b'. 'c':'d' )",
        ] {
            let err = NewParser::new(src)
                .parse_program()
                .expect_err("match on the RHS of an assignment must be rejected");
            let msg = err.to_string();
            assert!(msg.contains("'?' needs a subject"), "got: {msg}");
            assert!(!msg.contains("is a bare value"), "got generic message: {msg}");
        }
    }

    #[test]
    fn save_states_must_be_the_final_statement() {
        let err = NewParser::new("save_states()\nprint(text = 'after')")
            .parse_program()
            .expect_err("a statement after save_states must be rejected");
        assert!(
            err.to_string().contains("save_states must be the final statement"),
            "got: {err}"
        );
    }

    /// Flattens an order into every task it contains, descending through serial/parallel groupings.
    fn flatten_tasks(order: &[Task]) -> Vec<Task> {
        fn walk(task: &Task, out: &mut Vec<Task>) {
            out.push(task.clone());
            if let Some(subtasks) = task.get("tasks").and_then(Value::as_array) {
                for sub in subtasks {
                    if let Some(map) = sub.as_object() {
                        walk(map, out);
                    }
                }
            }
        }
        let mut out = Vec::new();
        for task in order {
            walk(task, &mut out);
        }
        out
    }

    fn find_cmd<'a>(tasks: &'a [Task], cmd: &str) -> &'a Task {
        tasks
            .iter()
            .find(|t| t.get("cmd").and_then(Value::as_str) == Some(cmd))
            .unwrap_or_else(|| panic!("no task with cmd {cmd}"))
    }

    #[test]
    fn no_arg_function_call_routes_to_function_not_proc() {
        // `f()` with no args used to lower as a proc call; now a name known to be a function is
        // routed to `__call_function` (and never `__call_proc`).
        let program = NewParser::new("define f() atom{ result = 'x' }\ny = f()")
            .parse_program()
            .expect("parse");
        let tasks = flatten_tasks(&program.order);
        assert!(
            !tasks
                .iter()
                .any(|t| t.get("cmd").and_then(Value::as_str) == Some("call_proc")),
            "no-arg function call must not lower as a proc"
        );
        assert_eq!(find_cmd(&tasks, "call_function")["function_name"], "f");
    }

    #[test]
    fn a_producer_carries_its_destructuring_pattern() {
        // The left of an `=` grants write permission, so the command holds the keys itself: no
        // temporary, no separate unpack step, nothing wrapping it.
        let program = NewParser::new("( exit_code = code stdout = out ) = shell(command = 'ls')")
            .parse_program()
            .expect("parse");
        assert_eq!(program.order.len(), 1);
        let task = &program.order[0];
        assert_eq!(task["cmd"], "shell");
        assert_eq!(task.get("output_name"), None);
        assert_eq!(
            task["pattern"]["__obj__"]["stdout"]["__bind__"],
            Value::String("out".to_string())
        );

        // A value with no producer to hand the pattern to still unpacks from a temporary.
        let program = NewParser::new("( a = x ) = ( a = 1 )")
            .parse_program()
            .expect("parse");
        let tasks = flatten_tasks(&program.order);
        assert!(
            tasks
                .iter()
                .any(|t| t.get("cmd").and_then(Value::as_str) == Some("destructure")),
            "an object literal has no producer, so it keeps the unpack step"
        );
    }

    #[test]
    fn function_call_interpolation_lowers_to_prelude() {
        // `{ f(...) }` in a string becomes a prelude `__call_function` into a temp, and the string
        // is rewritten to reference that temp.
        let program = NewParser::new("define f(x) atom{ result = '{x}' }\ny = 'got {f(x = 1)}'")
            .parse_program()
            .expect("parse");
        let tasks = flatten_tasks(&program.order);
        let call = find_cmd(&tasks, "call_function");
        assert_eq!(call["function_name"], "f");
        let temp = call["output_name"].as_str().expect("temp name");
        // The original assignment now reads the temp rather than the raw call.
        let assign = tasks
            .iter()
            .find(|t| t.get("assign").and_then(Value::as_bool) == Some(true))
            .expect("assignment task");
        assert_eq!(assign["item"], Value::String(format!("got {{{temp}}}")));
    }

    #[test]
    fn call_in_replacement_value_lowers_into_per_map_prelude() {
        // A call in a replace *value* depends on the match captures, so it must stay attached to the
        // map (run per match) rather than hoist to a prelude before the replace, where the captures
        // don't exist. The call lands in the map's own `preludes`; the value reads its temp.
        let program =
            NewParser::new("define f(x) atom{ result = '{x}' }\ny = 'q' @@( '*a*' : 'b{f(x={2})}' )")
                .parse_program()
                .expect("parse");
        let tasks = flatten_tasks(&program.order);
        // The call is not lifted out: flattening the order (which descends task lists, not maps)
        // surfaces no sibling `__call_function`.
        assert!(
            tasks
                .iter()
                .all(|t| t.get("cmd").and_then(Value::as_str) != Some("call_function")),
            "the call must not hoist out of the replacement value"
        );
        let replace = tasks
            .iter()
            .find(|t| t.get("cmd").and_then(Value::as_str) == Some("replace"))
            .expect("replace task");
        let map = replace["maps"].as_array().expect("maps")[0]
            .as_object()
            .expect("map entry");
        let preludes = map
            .get("preludes")
            .and_then(Value::as_array)
            .expect("map carries per-match preludes");
        let call = preludes
            .iter()
            .find(|t| t.get("cmd").and_then(Value::as_str) == Some("call_function"))
            .expect("call in the map's preludes");
        assert_eq!(call["function_name"], "f");
        let temp = call["output_name"].as_str().expect("temp name");
        assert_eq!(map["value"], Value::String(format!("b{{{temp}}}")));
    }

    #[test]
    fn stray_closers_error_instead_of_hanging() {
        // A leading `}` (or any closer with no matching opener) once spun the statement loop
        // forever, growing `order` without bound. Each of these must now fail to parse promptly.
        for src in ["}", ")", "} | foo,bar = (foo,bar) loop{ }", "{ print(text='hi') )"] {
            let err = NewParser::new(src)
                .parse_program()
                .expect_err("malformed program must be rejected");
            assert!(
                err.to_string().contains("unexpected"),
                "expected an 'unexpected' parse error for {src:?}, got: {err}"
            );
        }
    }

    #[test]
    fn parse_errors_always_carry_a_line() {
        // Every parse error must name a source line. These snippets hit error sites that once
        // emitted bare, line-less messages (duplicate args, a double-bound output_name); the
        // statement-level backstop now prefixes the line for any site that forgets to. The line is
        // pinned where it matters: the duplicate is on the third line of the source.
        let cases = [
            "print(text = 'a', text = 'b')",
            "x = user_input(prompt = 'p', output_name = 'y')",
            "\n\nprint(text = 'a', text = 'b')",
        ];
        for src in cases {
            let err = NewParser::new(src)
                .parse_program()
                .expect_err("malformed program must be rejected")
                .to_string();
            assert!(
                err.starts_with("line "),
                "parse error should name a line, got: {err}"
            );
        }
        let multiline = NewParser::new("\n\nprint(text = 'a', text = 'b')")
            .parse_program()
            .unwrap_err()
            .to_string();
        assert!(
            multiline.starts_with("line 3:"),
            "line should point at the offending statement, got: {multiline}"
        );
    }

    #[test]
    fn assignment_to_call_injects_output_name() {
        let mut parser = NewParser::new("name = user_input(prompt = 'Name?')");

        let program = parser.parse_program().expect("parse");

        assert_eq!(program.order[0]["cmd"], "user_input");
        assert_eq!(program.order[0]["output_name"], "name");
        assert_eq!(program.order[0]["prompt"], "Name?");
    }

    #[test]
    fn assignment_to_value_lowers_to_assign_task() {
        let mut parser = NewParser::new("foo = bar");

        let program = parser.parse_program().expect("parse");

        assert_eq!(program.order[0]["assign"], true);
        assert_eq!(program.order[0]["output_name"], "foo");
        assert_eq!(program.order[0]["item"], "bar");
    }

    #[test]
    fn quoted_assignment_to_call_injects_output_name() {
        let mut parser = NewParser::new("'{name} age' = user_input(prompt = 'Age?')");

        let program = parser.parse_program().expect("parse");

        assert_eq!(program.order[0]["cmd"], "user_input");
        assert_eq!(program.order[0]["output_name"], "{name} age");
    }

    /// A missing closer must be blamed on the construct that opened, not on whatever line the
    /// parser finally choked on — the swallowed text is usually valid-looking, so the failure can
    /// land arbitrarily far below the real mistake (or, worse, not fail at all).
    #[test]
    fn a_missing_closer_names_the_line_that_opened_it() {
        let cases = [
            // (source, substring the message must contain)
            (
                "define f(text) atom{\n    true ?(\n        'true': { }\n        'false': print(text={text})\n}\nx = 1",
                "unclosed '?' from line 2",
            ),
            ("x = \"a\" @@(\n    'a': b\ny = 1", "in the '@@(' from line 1"),
            ("x = [a] @(\n    'a': [b]\ny = 1", "in the '@(' from line 1"),
            ("print(text = hi\ny = 1", "unclosed '(' from line 1"),
            ("x = [ a, b\ny = 1", "unclosed '[' from line 1"),
            ("define f(a) atom{\n    result = {a}\nx = 1", "unclosed block from line 1"),
            ("o = ( a = 1\ny = \"tail\"", "'(' from line 1 opens an object"),
            // The nastiest one: the call's own `)` would otherwise close the object, and the
            // program parses into something nobody wrote.
            ("o = ( a = 1\nprint(text=hi)", "object opened by the '(' on line 1"),
        ];
        for (source, expected) in cases {
            let err = NewParser::new(source)
                .parse_program()
                .expect_err(&format!("should not parse: {source:?}"))
                .to_string();
            assert!(
                err.contains(expected),
                "for {source:?}\n  expected message containing {expected:?}\n  got {err:?}"
            );
        }
    }

    /// A scopeless block has nowhere to hold writes until the end, so the runtime runs it like any
    /// other block and `atom` does nothing at all. Say so instead of accepting the word.
    #[test]
    fn atom_without_a_scope_is_rejected() {
        let source = "atom{\n    a = 1\n}";
        let err = NewParser::new(source)
            .parse_program()
            .expect_err("a bare atom block should not parse")
            .to_string();
        assert!(err.contains("'atom' needs a scope"), "got {err:?}");
        // `loop` has no such requirement: it is about repeating the body, not about its writes.
        NewParser::new("loop{\n    a = 1\n    exit()\n}")
            .parse_program()
            .expect("a bare loop block is still fine");
        // The scoped forms still take it.
        NewParser::new("out = ( a ) atom{\n    out = '{a}'\n}")
            .parse_program()
            .expect("a proc that names its keys can be atomic");
        NewParser::new("define f(a) atom{\n    result = '{a}'\n}")
            .parse_program()
            .expect("a function can be atomic");
    }

    /// Commas are optional everywhere a list of things is written — whitespace separates just as
    /// well. List, object and argument entries already worked this way; key lists did not.
    /// A stray object or list where a statement belongs is nearly always an entry that drifted out
    /// of the brackets around it. It used to be taken for a raw task object, so the program parsed
    /// and the analyzer reported `Task missing 'cmd' string` with no line to look at.
    #[test]
    fn a_bare_object_or_list_statement_names_its_line() {
        for (source, expected) in [
            (
                "x = 1\n( role = user content = hi )\nprint(text = done)",
                "line 2: '(role=user content=hi)' is not a statement",
            ),
            (
                "x = 1\n[ a, b ]\nprint(text = done)",
                "line 2: '[a b]' is not a statement",
            ),
        ] {
            let err = NewParser::new(source)
                .parse_program()
                .expect_err(&format!("should not parse: {source:?}"))
                .to_string();
            assert!(err.contains(expected), "for {source:?} got {err:?}");
        }
    }

    /// A `{ … }` inside a string is an expression, so a string inside it is that expression's own
    /// and does not end the outer one. Before, `'{f(x = 'a')}'` ended at the third quote and the
    /// remainder became stray tokens, reported far from the real mistake.
    #[test]
    fn a_nested_string_may_reuse_the_enclosing_quote_inside_an_interpolation() {
        let program = NewParser::new("out = '{strip(text = 'a')}!'")
            .parse_program()
            .expect("a nested same-quote string inside an interpolation should parse");
        let tasks = flatten_tasks(&program.order);
        let strip = find_cmd(&tasks, "strip");
        assert_eq!(strip["text"], Value::String("a".to_string()));

        // `\{` is a literal brace, so it does not open a region that swallows the quote.
        let program = NewParser::new("out = 'a \\{ b'\nnext = 1")
            .parse_program()
            .expect("an escaped brace is literal");
        let tasks = flatten_tasks(&program.order);
        let literal = format!("a {}{{ b", crate::common::ESCAPE);
        assert!(tasks.iter().any(|t| t.get("item") == Some(&Value::String(literal.clone()))));

        // An unescaped one that never closes now names the line the string started on.
        let err = NewParser::new("x = 1\nout = 'a { b'\ny = 2")
            .parse_program()
            .expect_err("an unclosed interpolation should not parse")
            .to_string();
        assert!(
            err.contains("line 2: a string has a '{' that is never closed"),
            "{err}"
        );
    }

    #[test]
    fn key_lists_separate_on_whitespace_as_well_as_commas() {
        let pairs = [
            // (with commas, without) — the two must lower identically.
            (
                "define f(a, b) atom{ result = '{a}{b}' }",
                "define f(a b) atom{ result = '{a}{b}' }",
            ),
            // A default value still binds to the name before it, spaces around the `=` or not.
            (
                "define f(a, b = '!') atom{ result = '{a}{b}' }",
                "define f(a b = '!') atom{ result = '{a}{b}' }",
            ),
            (
                "p = 1\nq = 1\nq, p = (p, q) atom{ q = '{p}' }",
                "p = 1\nq = 1\nq p = (p q) atom{ q = '{p}' }",
            ),
            ("x = [1, 2]", "x = [1 2]"),
            ("o = ( a = 1, b = 2 )", "o = ( a = 1 b = 2 )"),
            (
                "print(text = list_join(list = [a, b], between = '-'))",
                "print(text = list_join(list = [a b] between = '-'))",
            ),
            ("[a, b] = [1, 2]", "[a b] = [1 2]"),
        ];
        for (with, without) in pairs {
            let commas = NewParser::new(with).parse_program().expect("parse");
            let spaces = NewParser::new(without).parse_program().expect("parse");
            assert_eq!(
                commas.order, spaces.order,
                "these should parse the same:\n  {with:?}\n  {without:?}"
            );
        }

        // A key can still be quoted to hold whitespace, and an interpolated key's braces protect
        // the spaces inside them — `{first name}_x` is one key, not two.
        assert_eq!(
            NewParser::split_key_list("{first name}_x, b c"),
            vec!["{first name}_x", "b", "c"]
        );
        let program = NewParser::new("'first name' = Ada\n{first name}_x = 1")
            .parse_program()
            .expect("parse");
        assert_eq!(program.order[1]["output_name"], "{first name}_x");
    }

    #[test]
    fn well_formed_nesting_still_parses() {
        // The guards above key off delimiters that cannot appear where they fire, so nesting that
        // legitimately uses them must be unaffected.
        let sources = [
            "o = ( a = [1, 2], b = ( c = 3 ) )",
            "print(text = list_join(list = [a, b], between = '-'))",
            "x = 'a'\n{x} ?( 'a': { y = [1] } )",
            "x = 'a' @@( 'a': b '*': '{1}' )",
            "q, r = (a, b) atom{ q = 1 r = 2 }",
            // A quoted key may contain the very characters the key scan stops on.
            "o = ( 'weird(key)' = 1 )",
        ];
        for source in sources {
            NewParser::new(source)
                .parse_program()
                .unwrap_or_else(|e| panic!("should parse: {source:?}\n  got {e}"));
        }
    }

    #[test]
    fn expressions_in_value_position_lower_to_embedded_tasks() {
        // The same expression grammar as an assignment's right-hand side, in an object's value:
        // it lowers to the task it would be as a statement, marked `__expr` and with no
        // `output_name` (the runtime supplies one when it evaluates it in place).
        let mut parser = NewParser::new("o = ( show = {blind} @( true: false false: true ) )");
        let program = parser.parse_program().expect("parse");
        let show = &program.order[0]["item"]["show"];
        assert_eq!(show["cmd"], "replace");
        assert_eq!(show["__expr"], json!(true));
        assert_eq!(show["item"], "{blind}");
        assert_eq!(show["repeat"], json!(false));
        assert_eq!(show.get("output_name"), None);

        // A call argument is the same story.
        let mut parser = NewParser::new("print(text = list_join(list = {items}, between = '-'))");
        let program = parser.parse_program().expect("parse");
        let text = &program.order[0]["text"];
        assert_eq!(text["cmd"], "list_join");
        assert_eq!(text["__expr"], json!(true));
    }

    #[test]
    fn replacement_maps_keep_source_order() {
        let mut parser = NewParser::new(
            r#"
            .. This comment should be ignored.
            out = {source} @@(
                first: {1}
                .. Comments are valid inside replacement maps.
                second: done
            )
            "#,
        );

        let program = parser.parse_program().expect("parse");
        assert_eq!(program.order[0]["cmd"], "replace");
        assert_eq!(program.order[0]["item"], "{source}");
        let maps = program.order[0]["maps"].as_array().unwrap();
        assert_eq!(maps[0]["pattern"], json!("first"));
        assert_eq!(maps[0]["value"], "{1}");
        assert_eq!(maps[1]["pattern"], json!("second"));
        assert_eq!(maps[1]["value"], "done");
    }


    #[test]
    fn hash_is_plain_bare_text_not_comment() {
        let mut parser = NewParser::new("tag = #notacomment");

        let program = parser.parse_program().expect("parse");

        assert_eq!(program.order[0]["item"], "#notacomment");
    }

    #[test]
    fn hash_is_allowed_in_bare_assignment_key() {
        let mut parser = NewParser::new("foo#bar = baz");

        let program = parser.parse_program().expect("parse");

        assert_eq!(program.order[0]["output_name"], "foo#bar");
        assert_eq!(program.order[0]["item"], "baz");
    }

    #[test]
    fn triple_strings_are_dedented() {
        let mut parser = NewParser::new(
            r#"
            print(text = """
                Good day!
                See me.
            """)
            "#,
        );

        let program = parser.parse_program().expect("parse");

        assert_eq!(program.order[0]["text"], "Good day!\nSee me.");
    }

    #[test]
    fn escaped_newline_does_not_defeat_triple_string_dedent() {
        // An escaped `\n` inside a triple string must be applied *after* dedenting. Earlier it was
        // expanded first, so the run after `\n` looked like a zero-indent line and dragged the
        // common indent to 0, leaving every other line with its source indentation intact.
        let mut parser = NewParser::new(
            r#"
            print(text = """
                one\ntwo
                three
            """)
            "#,
        );

        let program = parser.parse_program().expect("parse");

        assert_eq!(program.order[0]["text"], "one\ntwo\nthree");
    }

    #[test]
    fn parses_parallel_and_match_syntax() {
        let mut parser = NewParser::new(
            r#"
            { print(text = "A") } & { print(text = "B") }
            {choice} ?(
                yes : print(text = "yes")
                "*" : print(text = "fallback")
            )
            "#,
        );

        let program = parser.parse_program().expect("parse");

        assert_eq!(program.order[0]["cmd"], "parallel_wait");
        assert_eq!(program.order[1]["cmd"], "proc");
    }

    #[test]
    fn parses_one_sided_race_operators_with_racer_index() {
        // `|&` racer is the left branch (index 0); `&|` racer is the right branch (index 1).
        let mut parser = NewParser::new(
            r#"
            { print(text = "A") } |& { print(text = "B") }
            { print(text = "C") } &| { print(text = "D") }
            "#,
        );
        let program = parser.parse_program().expect("parse");
        assert_eq!(program.order[0]["cmd"], "parallel_one_sided");
        assert_eq!(program.order[0]["racer"], 0);
        assert_eq!(program.order[1]["cmd"], "parallel_one_sided");
        assert_eq!(program.order[1]["racer"], 1);
    }

    #[test]
    fn one_sided_race_caps_at_two_branches() {
        let mut parser = NewParser::new(r#"{ print(text = "A") } |& { print(text = "B") } |& { print(text = "C") }"#);
        let err = parser.parse_program().expect_err("a third branch must be rejected");
        assert!(
            err.to_string().contains("joins exactly two branches"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn one_sided_race_digraph_requires_adjacent_chars() {
        // `& |` (with a space) is a plain wait followed by a stray `|`, not a one-sided race.
        let mut parser = NewParser::new(r#"{ print(text = "A") } & | { print(text = "B") }"#);
        assert!(parser.parse_program().is_err());
    }

    #[test]
    fn parses_scoped_proc_assignment() {
        let mut parser = NewParser::new(
            r#"
            foo = one
            bar,baz = (foo) atom{
                bar = "{foo}"
                baz = two
            }
            "#,
        );

        let program = parser.parse_program().expect("parse");
        assert_eq!(program.order[1]["cmd"], "declared_proc");
        assert_eq!(program.order[1]["scoped"], true);
        assert_eq!(program.order[1]["atom"], true);
        assert_eq!(program.order[1]["read_keys"], json_array(["foo"]));
        assert_eq!(program.order[1]["write_keys"], json_array(["bar", "baz"]));
    }

    #[test]
    fn parses_named_proc_definition_and_call() {
        let mut parser = NewParser::new(
            r#"
            out = copy_value(input) atom{
                out = "{input}"
            }
            input = hello
            out = copy_value(input)
            "#,
        );

        let program = parser.parse_program().expect("parse");
        assert!(program.named_procs.contains_key("copy_value"));
        assert_eq!(program.order[0]["cmd"], "proc");
        assert_eq!(program.order[2]["cmd"], "call_proc");
    }

    #[test]
    fn parses_function_definition_and_call() {
        let mut parser = NewParser::new(
            r#"
            define echo(value) atom{
                result = "{value}"
            }
            out = echo(value = hello)
            "#,
        );

        let program = parser.parse_program().expect("parse");
        assert!(program.functions.contains_key("echo"));
        assert_eq!(program.order[1]["cmd"], "call_function");
    }

    #[test]
    fn brackets_outside_braces_are_text() {
        let mut parser = NewParser::new(
            r#"
            xs = [a, b, c]
            last = xs[-1]
            tail = [xs[2:-1] b]
            length(xs) ?(
                3 : print(text = "three")
                "*" : print(text = "other")
            )
            "#,
        );

        let program = parser.parse_program().expect("parse");
        assert_eq!(program.order[1]["item"], "xs[-1]");
        assert_eq!(program.order[2]["item"], json!(["xs[2:-1]", "b"]));
        assert_eq!(program.order[3]["cmd"], "proc");
    }

    #[test]
    fn parses_standalone_insert_value() {
        let value = parse_insert_value("(name = Ada, age = 36)").expect("parse");

        assert_eq!(value["name"], "Ada");
        // Scalars are strings now; `36` is just text.
        assert_eq!(value["age"], Value::String("36".to_string()));
    }

    #[test]
    fn standalone_insert_values_use_dot_comments() {
        let value = parse_insert_value(
            r#"
            (
                name = Ada
                .. comment
                age = 36
            )
            "#,
        )
        .expect("parse");

        assert_eq!(value["name"], "Ada");
        assert_eq!(value["age"], Value::String("36".to_string()));
    }




    fn json_array<const N: usize>(items: [&str; N]) -> Value {
        Value::Array(
            items
                .into_iter()
                .map(|item| Value::String(item.to_string()))
                .collect(),
        )
    }
}
