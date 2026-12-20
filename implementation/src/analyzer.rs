use crate::common::{resolve_path, wildcard_match};
use crate::interp::{extract_insert_keys, get_interpdata, get_simple_insertkey};
use crate::model::{FunctionDef, NamedProc, Program, ProgramLoadContext, Task};
use anyhow::{Result, anyhow};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

#[derive(Debug)]
pub struct Diagnostic {
    pub message: String,
    pub label: Option<String>,
    pub line: Option<i64>,
}

pub fn analyze_program(program: &Program, ctx: &ProgramLoadContext) -> Result<()> {
    let mut diags = Vec::new();

    let default_inserts = program
        .default_state
        .get("inserts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let named_procs = program.named_procs.keys().cloned().collect::<HashSet<_>>();
    let functions = program.functions.keys().cloned().collect::<HashSet<_>>();
    // Each user function's inferred result shape, so destructuring `… = f(…)` can be checked
    // against what `f` actually returns (best-effort; unprovable cases stay `Unknown`).
    let function_shapes = infer_function_shapes(&program.functions);

    let no_labels = HashSet::new();

    analyze_task_list(
        &program.order,
        "order",
        &no_labels,
        &default_inserts,
        ctx,
        &program.completion_args,
        &function_shapes,
        &mut diags,
    );

    for (name, proc) in &program.named_procs {
        validate_named_proc(name, proc, &mut diags);
        analyze_task_list(
            &[proc.body.clone()],
            &format!("named proc {name}"),
            &no_labels,
            &default_inserts,
            ctx,
            &program.completion_args,
            &function_shapes,
            &mut diags,
        );
    }

    for (name, function) in &program.functions {
        validate_function(name, function, &mut diags);
        analyze_task_list(
            &[function.body.clone()],
            &format!("function {name}"),
            &no_labels,
            &default_inserts,
            ctx,
            &program.completion_args,
            &function_shapes,
            &mut diags,
        );
    }

    check_every_path_returns(program, &mut diags);
    analyze_calls(&program.order, &named_procs, &functions, &mut diags);
    check_function_output_names(program, &mut diags);
    check_function_calls(program, &mut diags);

    // Definedness: a plain `{key}` interpolated at the top level must have been assigned by an
    // earlier statement in program order. The check is order-sensitive — interpolating a key that
    // is not yet assigned is an error everywhere, with no lenient contexts — and a key written only
    // inside a *scoped* proc does not leak to the top level. Resumed runs are unaffected: a loaded save restores
    // both the inserts and the order index, so execution continues past the seeding statements
    // that already ran. Scoped procs and functions are checked by validate_scoped_access above.
    let ambient_keys = ambient_insert_keys(ctx);
    validate_top_level(&program.order, &default_inserts, &ambient_keys, &mut diags);

    // Capture groups: `{n}` is only ever bound inside a match/replace case, and only up to the
    // number of wildcards that case's pattern carries. `{2}` outside any case — or in a case
    // whose pattern has fewer than two wildcards — can never be set.
    check_capture_groups(&program.order, 0, &mut diags);
    for proc in program.named_procs.values() {
        check_capture_groups(std::slice::from_ref(&proc.body), 0, &mut diags);
    }
    for function in program.functions.values() {
        check_capture_groups(std::slice::from_ref(&function.body), 0, &mut diags);
    }

    // Reserved write keys: assigning a key whose name interpolation reserves (a capture group,
    // `{ARGn}`, `{HH:MM}`, a style key) stores a value `{key}` can never read back, since `{key}`
    // resolves to the reserved meaning instead. Flag such writes as the near-certain mistakes they
    // are. Walks every task object in the program (order, procs, functions).
    for task in &program.order {
        check_reserved_write_keys(&Value::Object(task.clone()), &mut diags);
    }
    for proc in program.named_procs.values() {
        check_reserved_write_keys(&Value::Object(proc.body.clone()), &mut diags);
    }
    for function in program.functions.values() {
        check_reserved_write_keys(&Value::Object(function.body.clone()), &mut diags);
    }

    // Type/flow analysis: track each insert's type (string vs list) as it flows through the
    // program and flag uses that are *provably* the wrong type — embedding a list in text, or
    // handing a command an argument of a type it cannot accept. We only complain when we can
    // prove the conflict; anything we cannot pin down stays `Unknown` and is left alone, so
    // the check never forces a useless assignment just to keep the validator happy.
    let mut env = seed_env(&default_inserts);
    type_check_tasks(&program.order, &mut env, &mut diags);
    for proc in program.named_procs.values() {
        let mut e = TypeEnv::new();
        type_check_tasks(std::slice::from_ref(&proc.body), &mut e, &mut diags);
    }
    for function in program.functions.values() {
        let mut e = TypeEnv::new();
        type_check_tasks(std::slice::from_ref(&function.body), &mut e, &mut diags);
    }

    if diags.is_empty() {
        Ok(())
    } else {
        let mut msg = String::from("Program validation failed:\n");
        let mut seen = HashSet::new();
        for d in diags {
            if !seen.insert((d.line, d.message.clone())) {
                continue;
            }
            let line = d.line.map(|l| format!("line {l}")).unwrap_or_default();
            let label = d.label.unwrap_or_default();
            msg.push_str(&format!(" - {line} {label} {}\n", d.message));
        }
        Err(anyhow!(msg))
    }
}

fn validate_named_proc(name: &str, proc: &NamedProc, diags: &mut Vec<Diagnostic>) {
    let _atom = proc.atom;
    if proc.outputs.is_empty() {
        diags.push(Diagnostic {
            message: format!("Named proc '{name}' must declare at least one output"),
            label: None,
            line: Some(proc.line),
        });
    }
    validate_scoped_access(
        &proc.body,
        &proc.inputs.iter().cloned().collect(),
        &proc.outputs.iter().cloned().collect(),
        proc.line,
        diags,
    );
}

fn validate_function(name: &str, function: &FunctionDef, diags: &mut Vec<Diagnostic>) {
    let _atom = function.atom;
    let mut seen = HashSet::new();
    for param in &function.params {
        if !seen.insert(param.name.clone()) {
            diags.push(Diagnostic {
                message: format!("Function '{name}' has duplicate parameter '{}'", param.name),
                label: None,
                line: Some(function.line),
            });
        }
    }
    let reads = function
        .params
        .iter()
        .map(|p| p.name.clone())
        .collect::<HashSet<_>>();
    validate_scoped_access(
        &function.body,
        &reads,
        &key_set(&function.body, "write_keys").into_iter().collect(),
        function.line,
        diags,
    );
}

fn analyze_calls(
    tasks: &[Task],
    named_procs: &HashSet<String>,
    functions: &HashSet<String>,
    diags: &mut Vec<Diagnostic>,
) {
    for task in tasks {
        if let Some(cmd) = task.get("cmd").and_then(Value::as_str) {
            match cmd {
                "call_proc" => {
                    if let Some(name) = task.get("proc_name").and_then(Value::as_str) {
                        if !named_procs.contains(name) {
                            diags.push(diag(task, format!("Unknown named proc '{name}'")));
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(subtasks) = task.get("tasks").and_then(Value::as_array) {
            let subtasks = subtasks
                .iter()
                .filter_map(|v| super_task(v).ok())
                .collect::<Vec<_>>();
            analyze_calls(&subtasks, named_procs, functions, diags);
        }
    }
}

/// Every function call, wherever it sits, must name a function and match its parameters. One called
/// in value position (`print(text = f())`) must also return: its call stands for that value.
fn check_function_calls(program: &Program, diags: &mut Vec<Diagnostic>) {
    fn walk(value: &Value, program: &Program, diags: &mut Vec<Diagnostic>) {
        match value {
            Value::Object(obj) => {
                if obj.get("cmd").and_then(Value::as_str) == Some("call_function") {
                    let name = obj.get("function_name").and_then(Value::as_str).unwrap_or("");
                    let embedded = is_embedded_expr(obj);
                    match program.functions.get(name) {
                        None => diags.push(diag(obj, format!("Unknown function '{name}'"))),
                        Some(function) => {
                            check_function_args(obj, name, function, diags);
                            let assigned = obj.get("output_name").and_then(Value::as_str).is_some_and(|n| n != crate::common::DISCARD)
                                || obj.contains_key("pattern");
                            if (embedded || assigned) && !scope_assigns_key(&function.body, crate::common::RETURN_KEY) {
                                diags.push(diag(
                                    obj,
                                    format!("function '{name}' never calls 'return(…)', so a call to it has no value to use here"),
                                ));
                            }
                        }
                    }
                }
                for v in obj.values() {
                    walk(v, program, diags);
                }
            }
            Value::Array(items) => {
                for v in items {
                    walk(v, program, diags);
                }
            }
            _ => {}
        }
    }
    for task in &program.order {
        walk(&Value::Object(task.clone()), program, diags);
    }
    for proc in program.named_procs.values() {
        walk(&Value::Object(proc.body.clone()), program, diags);
    }
    for function in program.functions.values() {
        walk(&Value::Object(function.body.clone()), program, diags);
    }
}

/// A call's arguments against `function`'s parameters: each argument names a parameter, and each
/// parameter without a default is given. Unknown names come first, since a misspelled argument is
/// also what leaves its parameter missing.
fn check_function_args(call: &Task, name: &str, function: &crate::model::FunctionDef, diags: &mut Vec<Diagnostic>) {
    let params = || function.params.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", ");
    let args = call.get("args").and_then(Value::as_object);
    for key in args.into_iter().flat_map(|a| a.keys()) {
        if !function.params.iter().any(|p| p.name == *key) {
            let known = if function.params.is_empty() { "it takes none".to_string() } else { format!("its parameters: {}", params()) };
            diags.push(diag(call, format!("Function '{name}' got unknown argument '{key}' ({known})")));
        }
    }
    for param in &function.params {
        if param.default.is_none() && !args.is_some_and(|a| a.contains_key(&param.name)) {
            diags.push(diag(call, format!("Function '{name}' missing argument '{}'", param.name)));
        }
    }
}

/// A function call used without an output name (`f(...)` as a bare statement) discards the
/// function's return value. That is only meaningful for a function that never calls `return` — a
/// pure side-effecting routine. A function that *does* call `return` produces a value, so it
/// must be called with an output name. This is decided statically here, at every call site.
fn check_function_output_names(program: &Program, diags: &mut Vec<Diagnostic>) {
    let result_functions: HashSet<&str> = program
        .functions
        .iter()
        .filter(|(_, f)| scope_assigns_key(&f.body, crate::common::RETURN_KEY))
        .map(|(name, _)| name.as_str())
        .collect();

    let mut roots: Vec<&Task> = program.order.iter().collect();
    for proc in program.named_procs.values() {
        roots.push(&proc.body);
    }
    for func in program.functions.values() {
        roots.push(&func.body);
    }
    for task in roots {
        walk_function_call_outputs(task, &result_functions, diags);
    }
}

fn walk_function_call_outputs(
    task: &Task,
    result_functions: &HashSet<&str>,
    diags: &mut Vec<Diagnostic>,
) {
    if task.get("cmd").and_then(Value::as_str) == Some("call_function") {
        if let Some(name) = task.get("function_name").and_then(Value::as_str) {
            // A destructuring pattern binds the result just as an output name does.
            let has_output = task.contains_key("pattern")
                || (task.contains_key("output_name") && task.get("bare").and_then(Value::as_bool) != Some(true));
            if !has_output && result_functions.contains(name) {
                diags.push(diag(
                    task,
                    format!(
                        "function '{name}' returns a value: assign it (`x = {name}(…)`), or \
                         discard it with `+ = {name}(…)`"
                    ),
                ));
            }
        }
    }
    for child in child_branch_tasks(task) {
        walk_function_call_outputs(&child, result_functions, diags);
    }
}

/// Whether running `task` ever assigns `key` *in the current scope*. Recurses through ordinary
/// nested blocks and match/replace branches (which share the scope), but enters a nested scoped
/// proc only when it exports `key` — a write inside a scope that does not export it stays local
/// and cannot define `key` here.
fn scope_assigns_key(task: &Task, key: &str) -> bool {
    if task.get("output_name").and_then(Value::as_str) == Some(key) {
        return true;
    }
    if task.get("cmd").and_then(Value::as_str) == Some("call_proc") {
        if let Some(outs) = task.get("outputs").and_then(Value::as_array) {
            if outs.iter().any(|o| o.as_str() == Some(key)) {
                return true;
            }
        }
    }
    if let Some(pattern) = task.get("pattern") {
        let mut binds = Vec::new();
        collect_pattern_binds(pattern, &mut binds);
        if binds.iter().any(|k| k == key) {
            return true;
        }
    }
    for child in child_branch_tasks(task) {
        let is_scoped_proc = child.get("cmd").and_then(Value::as_str) == Some("declared_proc")
            && child.get("scoped").and_then(Value::as_bool) == Some(true);
        if is_scoped_proc {
            let exports = child
                .get("write_keys")
                .and_then(Value::as_array)
                .is_some_and(|w| w.iter().any(|k| k.as_str() == Some(key)));
            if !exports {
                continue;
            }
        }
        if scope_assigns_key(&child, key) {
            return true;
        }
    }
    false
}

/// Sub-tasks that run as part of `task`: a block/proc/loop/for body (`tasks`) and each
/// match/replace case body (`cases[].tasks`).
/// A `name = { … }` block (marked `returns` by the parser) must reach a `return(…)` on every path,
/// or `name` could be left unset; so must a function that returns on any path.
fn check_every_path_returns(program: &Program, diags: &mut Vec<Diagnostic>) {
    fn walk(value: &Value, diags: &mut Vec<Diagnostic>) {
        match value {
            Value::Object(obj) => {
                if let Some(key) = obj.get("returns").and_then(Value::as_str) {
                    if !always_assigns(obj, key) {
                        let unset = if crate::runtime::is_generated_insert(key) {
                            String::new()
                        } else {
                            format!(", so '{key}' may be left unset")
                        };
                        diags.push(diag(obj, format!("not every path through this block reaches 'return(…)'{unset}")));
                    }
                }
                obj.values().for_each(|v| walk(v, diags));
            }
            Value::Array(items) => items.iter().for_each(|v| walk(v, diags)),
            _ => {}
        }
    }
    for task in &program.order {
        walk(&Value::Object(task.clone()), diags);
    }
    for proc in program.named_procs.values() {
        walk(&Value::Object(proc.body.clone()), diags);
    }
    for (name, function) in &program.functions {
        walk(&Value::Object(function.body.clone()), diags);
        let key = crate::common::RETURN_KEY;
        if scope_assigns_key(&function.body, key) && !always_assigns_in(&function.body, key) {
            diags.push(diag(
                &function.body,
                format!("function '{name}' calls 'return(…)' on some paths only, so a call to it may have no value"),
            ));
        }
    }
}

/// Whether `task` writes `key` however it runs: a write of `key` itself, a block or loop with such
/// a statement, a match whose every case does (a single case's implicit catch-all does not), all
/// branches of a race, or any branch of a `&` (which runs them all).
fn always_assigns(task: &Task, key: &str) -> bool {
    if task.get("output_name").and_then(Value::as_str) == Some(key) {
        return true;
    }
    let sequence = |tasks: Option<&Value>| tasks.and_then(Value::as_array).is_some_and(|tasks| {
        tasks.iter().filter_map(Value::as_object).any(|t| always_assigns(t, key))
    });
    match task.get("cmd").and_then(Value::as_str) {
        Some("proc") => sequence(task.get("tasks")),
        Some("declared_proc") => task.get("scoped").and_then(Value::as_bool) != Some(true) && sequence(task.get("tasks")),
        Some("match") => task.get("cases").and_then(Value::as_array).is_some_and(|cases| {
            cases.iter().all(|case| sequence(case.get("tasks")))
        }),
        Some("parallel_wait") => sequence(task.get("tasks")),
        Some("parallel_race" | "parallel_one_sided") => {
            task.get("tasks").and_then(Value::as_array).is_some_and(|branches| {
                branches.iter().filter_map(Value::as_object).all(|t| always_assigns(t, key))
            })
        }
        _ => false,
    }
}

/// [`always_assigns`] for the statements of a scoped body, which exports `key`.
fn always_assigns_in(body: &Task, key: &str) -> bool {
    body.get("tasks").and_then(Value::as_array).is_some_and(|tasks| {
        tasks.iter().filter_map(Value::as_object).any(|t| always_assigns(t, key))
    })
}

fn child_branch_tasks(task: &Task) -> Vec<Task> {
    let mut out = Vec::new();
    if let Some(subs) = task.get("tasks").and_then(Value::as_array) {
        out.extend(subs.iter().filter_map(|v| super_task(v).ok()));
    }
    if let Some(cases) = task.get("cases").and_then(Value::as_array) {
        for case in cases {
            if let Some(branch) = case
                .as_object()
                .and_then(|obj| obj.get("tasks"))
                .and_then(Value::as_array)
            {
                out.extend(branch.iter().filter_map(|v| super_task(v).ok()));
            }
        }
    }
    out
}

fn validate_scoped_access(
    task: &Task,
    read_keys: &HashSet<String>,
    write_keys: &HashSet<String>,
    line: i64,
    diags: &mut Vec<Diagnostic>,
) {
    let mut known = read_keys.clone();
    let no_concurrent = HashSet::new();
    validate_scoped_task(
        task,
        read_keys,
        write_keys,
        &mut known,
        line,
        false,
        &no_concurrent,
        diags,
    );
}

/// Order-sensitive definedness for the top-level program order. Reuses the scoped-access walk:
/// the top level has no read/write declarations (so the "only declared read access" check is
/// disabled by passing empty sets), and `known` starts from the default inserts. A `{key}` read
/// before anything assigns it — including a key written only inside a *scoped* proc, which never
/// leaks out — is flagged. `save_states`/`generation_args` are not in `program.order` (they are
/// hoisted into their own program fields), so their textual position is irrelevant, as it must be.
fn validate_top_level(
    tasks: &[Task],
    default_inserts: &Map<String, Value>,
    ambient_keys: &HashSet<String>,
    diags: &mut Vec<Diagnostic>,
) {
    let no_decls = HashSet::new();
    // `known` starts from the default inserts plus any ambient keys (e.g. files in --inserts-dir),
    // which the runtime resolves on demand and so are always available.
    let mut known: HashSet<String> = default_inserts.keys().cloned().collect();
    known.extend(ambient_keys.iter().cloned());
    for task in tasks {
        validate_scoped_task(task, &no_decls, &no_decls, &mut known, 0, true, &no_decls, diags);
    }
}

/// Keys the runtime can resolve without an in-program assignment: files in `--inserts-dir`
/// (`get_interpdata` reads `<key>` or `<key>.ie` there). Listed so the definedness check treats
/// them as available rather than flagging them as undefined.
fn ambient_insert_keys(ctx: &ProgramLoadContext) -> HashSet<String> {
    let mut keys = HashSet::new();
    if let Some(dir) = ctx.inserts_dir.as_ref() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    keys.insert(name.to_string());
                    if let Some(stripped) = name.strip_suffix(".ie") {
                        keys.insert(stripped.to_string());
                    }
                }
            }
        }
    }
    keys
}

/// The "read before it is available" message, phrased for the scope being validated.
fn await_unassigned_message(key: &str) -> String {
    format!(
        "Awaits '{key}', which is never assigned on any path that could reach it (a typo, or the \
         key is only written in an unrelated scope). An await can depend on an earlier assignment \
         or a concurrent sibling branch's write, but the key must be written somewhere reachable."
    )
}

fn read_before_use_message(key: &str, at_top_level: bool) -> String {
    if at_top_level {
        format!(
            "Interpolates '{{{key}}}', which is never assigned before this point in program \
             order, so interpolating it here is an error. Assign it earlier, or remove \
             the interpolation."
        )
    } else {
        format!("Scoped proc reads '{key}' before it is available")
    }
}

/// `task` with each `{ … }` block in its values (a value-position block, or a rule value's block
/// prelude) taken out, and those blocks. Statement lists (`tasks`, a match's `cases`) are the task's
/// own scopes and stay.
fn split_value_blocks(task: &Task) -> (Task, Vec<Task>) {
    fn walk(value: &mut Value, blocks: &mut Vec<Task>) {
        match value {
            Value::Object(obj) if obj.get("cmd").and_then(Value::as_str) == Some("proc") && obj.contains_key("returns") => {
                blocks.push(std::mem::take(obj));
                *value = Value::Null;
            }
            Value::Object(obj) => obj.values_mut().for_each(|v| walk(v, blocks)),
            Value::Array(items) => items.iter_mut().for_each(|v| walk(v, blocks)),
            _ => {}
        }
    }
    let mut host = task.clone();
    let mut blocks = Vec::new();
    // A `name = { … }` block is itself a statement list; only blocks inside its values split off.
    for (key, value) in host.iter_mut() {
        if !matches!(key.as_str(), "tasks" | "cases") {
            walk(value, &mut blocks);
        }
    }
    (host, blocks)
}

fn validate_scoped_task(
    task: &Task,
    read_keys: &HashSet<String>,
    write_keys: &HashSet<String>,
    known: &mut HashSet<String>,
    scope_line: i64,
    at_top_level: bool,
    // Keys a *concurrent sibling* parallel branch writes. Only `await_insert`/`await_empty` may
    // depend on these — that cross-branch dependency is exactly what an await synchronizes — while
    // a plain interpolation still treats a sibling's concurrent write as an unsynchronized race.
    concurrent: &HashSet<String>,
    diags: &mut Vec<Diagnostic>,
) {
    // `await_insert(k)`/`await_empty(k)` names a key by literal, not an interpolation, so it bypasses
    // the read loop below. Its key must still be assignable on some path that can reach the await —
    // earlier on every path (`known`) or by a concurrent sibling branch — otherwise it is a typo.
    // `await_insert` then blocks until the key is non-empty, so afterwards the key is provably
    // defined; `await_empty` may return with the key empty or unset, so it defines nothing.
    let cmd = task.get("cmd").and_then(Value::as_str);
    if matches!(cmd, Some("await_insert") | Some("await_empty")) {
        if let Some(key) = task.get("name").and_then(Value::as_str) {
            if !is_dynamic_or_special_key(key) {
                if !read_key_is_defined(key, known) && !concurrent.contains(key) {
                    diags.push(diag(task, await_unassigned_message(key)));
                }
                if cmd == Some("await_insert") {
                    known.insert(key.to_string());
                }
            }
        }
        return;
    }

    // A `{ … }` block in one of this task's values runs before the task reads it: its statements are
    // checked in order, each at its own line, and its writes stay its own except for its value.
    let (host, blocks) = split_value_blocks(task);
    let task = &host;
    for block in &blocks {
        let mut block_known = known.clone();
        for subtask in block.get("tasks").and_then(Value::as_array).into_iter().flatten().filter_map(|v| super_task(v).ok()) {
            validate_scoped_task(&subtask, read_keys, write_keys, &mut block_known, scope_line, at_top_level, concurrent, diags);
        }
        if let Some(key) = block.get("returns").and_then(Value::as_str) {
            known.insert(key.to_string());
        }
    }

    // Every interpolated key must be provably assigned before it is read — there are no lenient
    // contexts. A match subject/item or a replace item that names an unassigned key (typically a
    // typo) is a hard error here, not a silent "". The match/replace branch bodies are reached by
    // the recursion below and checked the same way.
    // A `~` arm in a match/replace catches a subject whose lookup resolves to nothing, so
    // that subject's keys are exempt from the "assigned before read" rule (the whole point of `~`).
    let undef_exempt = undefined_catch_subject_keys(task);
    for key in task_read_keys(task) {
        if is_dynamic_or_special_key(&key) || undef_exempt.contains(&key) {
            continue;
        }
        if !read_key_is_defined(&key, known) {
            diags.push(diag(task, read_before_use_message(&key, at_top_level)));
        }
    }

    for key in task_write_keys(task) {
        if is_dynamic_or_special_key(&key) {
            continue;
        }
        if read_keys.contains(&key) && !write_keys.contains(&key) {
            diags.push(diag(
                task,
                format!("Cannot write '{key}' because this scoped proc only declared read access"),
            ));
        }
        known.insert(key);
    }

    // `name = ~` / `delete(…)` leaves its keys unassigned.
    if task.get("cmd").and_then(Value::as_str) == Some("delete") {
        for wildcard in task.get("wildcards").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            if !wildcard.contains('{') {
                known.retain(|key| !wildcard_match(wildcard, key));
            }
        }
    }

    if task.get("cmd").and_then(Value::as_str) == Some("declared_proc") {
        let scoped = task.get("scoped").and_then(Value::as_bool).unwrap_or(false);
        if !scoped {
            if let Some(subtasks) = task.get("tasks").and_then(Value::as_array) {
                for subtask in subtasks.iter().filter_map(|v| super_task(v).ok()) {
                    validate_scoped_task(
                        &subtask,
                        read_keys,
                        write_keys,
                        known,
                        scope_line,
                        at_top_level,
                        concurrent,
                        diags,
                    );
                }
            }
            return;
        }

        let nested_reads = task
            .get("read_keys")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();
        let nested_writes = task
            .get("write_keys")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();
        for key in nested_reads.iter().chain(nested_writes.iter()) {
            if !known.contains(key) && !is_dynamic_or_special_key(key) {
                diags.push(diag(
                    task,
                    format!("Nested scoped proc references '{key}' before it is available"),
                ));
            }
        }
        if let Some(subtasks) = task.get("tasks").and_then(Value::as_array) {
            let nested_read_keys = nested_reads.clone();
            let mut nested_known = nested_reads;
            // A scoped proc is its own scope with its own declared keys; an outer parallel block's
            // concurrent writes do not carry across that boundary.
            let no_concurrent = HashSet::new();
            for subtask in subtasks.iter().filter_map(|v| super_task(v).ok()) {
                validate_scoped_task(
                    &subtask,
                    &nested_read_keys,
                    &nested_writes,
                    &mut nested_known,
                    scope_line,
                    false,
                    &no_concurrent,
                    diags,
                );
            }
        }
        return;
    }

    if task.get("cmd").and_then(Value::as_str) == Some("match") {
        let before_match = known.clone();
        let mut always_written: Option<HashSet<String>> = None;
        if let Some(cases) = task.get("cases").and_then(Value::as_array) {
            for case in cases {
                let Some(case_obj) = case.as_object() else {
                    continue;
                };
                // Patterns are interpolated against the subject before any branch runs, so any key
                // they name must be assigned by the time the match is reached (same rule as the
                // subject). Capture refs `{1}`, `{2}`, … are bound by the pattern, not read, and
                // are skipped as special keys.
                if let Some(pattern) = case_obj.get("pattern") {
                    for key in extract_insert_keys(pattern) {
                        if !is_dynamic_or_special_key(&key)
                            && !read_key_is_defined(&key, &before_match)
                        {
                            diags.push(diag(task, read_before_use_message(&key, at_top_level)));
                        }
                    }
                }
                let mut branch_known = before_match.clone();
                if let Some(branch_tasks) = case_obj.get("tasks").and_then(Value::as_array) {
                    for subtask in branch_tasks.iter().filter_map(|v| super_task(v).ok()) {
                        validate_scoped_task(
                            &subtask,
                            read_keys,
                            write_keys,
                            &mut branch_known,
                            scope_line,
                            at_top_level,
                            concurrent,
                            diags,
                        );
                    }
                }
                let branch_written = branch_known
                    .difference(&before_match)
                    .cloned()
                    .collect::<HashSet<_>>();
                always_written = Some(match always_written {
                    Some(existing) => existing
                        .intersection(&branch_written)
                        .cloned()
                        .collect::<HashSet<_>>(),
                    None => branch_written,
                });
            }
        }
        if let Some(always_written) = always_written {
            known.extend(always_written);
        }
        return;
    }

    let parallel_cmd = task.get("cmd").and_then(Value::as_str);
    if matches!(
        parallel_cmd,
        Some("parallel_wait") | Some("parallel_race") | Some("parallel_one_sided")
    ) {
        // Branches run concurrently, so a branch is analysed from the keys known *before* the
        // block — it cannot see a sibling's writes (there is no happens-before between them). What
        // survives the block depends on the combinator: `&` (wait) runs every branch to
        // completion, so any branch's writes are available afterward (union); `|` (race) cancels
        // the losers, so only keys written by *every* branch are guaranteed regardless of who wins
        // (intersection, exactly like match cases); `&|`/`|&` (one-sided) always run the racer to
        // completion but may cancel the waiter, so only the racer's writes are guaranteed.
        let is_race = parallel_cmd == Some("parallel_race");
        let one_sided = parallel_cmd == Some("parallel_one_sided");
        let racer = task.get("racer").and_then(Value::as_i64).unwrap_or(0) as usize;
        let before = known.clone();
        let branches: Vec<Task> = task
            .get("tasks")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(|v| super_task(v).ok()).collect())
            .unwrap_or_default();
        // Each branch's writes, so an await in one branch can be told what its *siblings* write —
        // the cross-branch dependency an await legitimately synchronizes. A branch is never given
        // its own writes here: depending on a not-yet-run write in the same branch would deadlock.
        let branch_writes: Vec<HashSet<String>> = branches
            .iter()
            .map(|b| {
                let mut w = HashSet::new();
                collect_writes(std::slice::from_ref(b), &mut w);
                w
            })
            .collect();
        let mut combined: Option<HashSet<String>> = None;
        for (i, branch) in branches.iter().enumerate() {
            let mut branch_known = before.clone();
            let mut branch_concurrent = concurrent.clone();
            for (j, writes) in branch_writes.iter().enumerate() {
                if j != i {
                    branch_concurrent.extend(writes.iter().cloned());
                }
            }
            validate_scoped_task(
                branch,
                read_keys,
                write_keys,
                &mut branch_known,
                scope_line,
                at_top_level,
                &branch_concurrent,
                diags,
            );
            // For a one-sided race only the racer is guaranteed to complete; the waiter may be
            // cancelled, so it contributes nothing to what is defined afterward.
            if one_sided && i != racer {
                continue;
            }
            // A race (or one-sided racer) branch that always diverges (e.g. ends in `goto`) never
            // falls through to the code after the block, so it contributes nothing there.
            if (is_race || one_sided) && diverges(branch) {
                continue;
            }
            let branch_written = branch_known
                .difference(&before)
                .cloned()
                .collect::<HashSet<_>>();
            combined = Some(match combined {
                None => branch_written,
                Some(existing) if is_race => existing
                    .intersection(&branch_written)
                    .cloned()
                    .collect::<HashSet<_>>(),
                Some(existing) => existing.union(&branch_written).cloned().collect(),
            });
        }
        if let Some(combined) = combined {
            known.extend(combined);
        }
        return;
    }

    if let Some(subtasks) = task.get("tasks").and_then(Value::as_array) {
        for subtask in subtasks.iter().filter_map(|v| super_task(v).ok()) {
            validate_scoped_task(
                &subtask,
                read_keys,
                write_keys,
                known,
                scope_line,
                at_top_level,
                concurrent,
                diags,
            );
        }
    }
}

/// Whether control provably cannot fall through past `task` — it always transfers elsewhere. Used
/// to exclude a race branch from the fall-through intersection: if a branch ends in an
/// unconditional `goto`, reaching the code after the race means a *different* branch won, so this
/// one's writes say nothing about what is defined there. Deliberately conservative: it only returns
/// `true` when divergence is certain (a trailing non-`CONTINUE` `goto`), so a branch is never
/// wrongly dropped from the intersection (which would over-state what is defined).
fn diverges(task: &Task) -> bool {
    if task.get("cmd").and_then(Value::as_str) == Some("goto") {
        return task.get("name").and_then(Value::as_str) != Some("CONTINUE");
    }
    task.get("tasks")
        .and_then(Value::as_array)
        .and_then(|tasks| tasks.iter().filter_map(|v| super_task(v).ok()).last())
        .is_some_and(|last| diverges(&last))
}

/// The subject keys a `~` arm exempts from definedness. Empty unless `task` is a match/replace/
/// whose arms include a `~` pattern — then it is the keys the subject interpolates.
fn undefined_catch_subject_keys(task: &Task) -> HashSet<String> {
    let (subject_field, arms_field) = match task.get("cmd").and_then(Value::as_str) {
        Some("match") => ("text", "cases"),
        Some("replace") => ("item", "maps"),
        _ => return HashSet::new(),
    };
    let has_undef_arm = task
        .get(arms_field)
        .and_then(Value::as_array)
        .is_some_and(|arms| {
            arms.iter().any(|arm| arm.get("pattern").is_some_and(crate::runtime::pattern_has_undefined))
        });
    if !has_undef_arm {
        return HashSet::new();
    }
    task.get(subject_field)
        .map(|subject| extract_insert_keys(subject).into_iter().collect())
        .unwrap_or_default()
}

fn task_read_keys(task: &Task) -> Vec<String> {
    let mut copy = Value::Object(task.clone());
    if let Value::Object(obj) = &mut copy {
        obj.remove("output_name");
        obj.remove("line");
        obj.remove("traceback_label");
        obj.remove("assign");
        obj.remove("tasks");
        match obj.get("cmd").and_then(Value::as_str) {
            Some("match") => {
                obj.remove("cases");
            }
            Some("declared_proc") => {
                obj.remove("read_keys");
                obj.remove("write_keys");
            }
            Some("call_proc") => {
                obj.remove("outputs");
            }
            _ => {}
        }
    }
    let mut keys = extract_insert_keys(&copy);
    // A `#( … )` also reads the lists it names bare (`sum(scores)`).
    if let Some(source) = task.get("expression").and_then(Value::as_str) {
        if let Ok(expr) = crate::math::parse_expression(source) {
            for (operand, _) in crate::math::operands(&expr) {
                if let crate::math::Operand::Name(name) = operand {
                    keys.push(name);
                }
            }
        }
    }
    // A rule's value reads the temps its own preludes define; those run per match right before the
    // value, so they are always assigned there — drop them from the definedness read set. That holds
    // for every `@`/`@@` in the task, its own or one nested in an argument or another rule. (The
    // prelude tasks' own arg reads are still scanned, and their `{n}` captures are special.)
    let mut temps = HashSet::new();
    replacement_prelude_temps(&Value::Object(task.clone()), &mut temps);
    keys.retain(|k| !temps.contains(k));
    keys
}

/// Every key a rule prelude writes: its output, a block's `return` key, and the outputs of the
/// statements inside it.
fn prelude_writes(task: &Value, out: &mut HashSet<String>) {
    for field in ["output_name", "returns"] {
        if let Some(name) = task.get(field).and_then(Value::as_str) {
            out.insert(name.to_string());
        }
    }
    for sub in task.get("tasks").and_then(Value::as_array).into_iter().flatten() {
        prelude_writes(sub, out);
    }
    for case in task.get("cases").and_then(Value::as_array).into_iter().flatten() {
        for sub in case.get("tasks").and_then(Value::as_array).into_iter().flatten() {
            prelude_writes(sub, out);
        }
    }
}

/// The output temp names of every per-match rule prelude anywhere in `value`.
fn replacement_prelude_temps(value: &Value, temps: &mut HashSet<String>) {
    match value {
        Value::Object(obj) => {
            if matches!(obj.get("cmd").and_then(Value::as_str), Some("replace")) {
                for entry in obj.get("maps").and_then(Value::as_array).into_iter().flatten() {
                    for prelude in entry.get("preludes").and_then(Value::as_array).into_iter().flatten() {
                        // A prelude block's own writes (its `return` target among them) are its
                        // locals.
                        prelude_writes(prelude, temps);
                    }
                }
            }
            obj.values().for_each(|v| replacement_prelude_temps(v, temps));
        }
        Value::Array(items) => items.iter().for_each(|v| replacement_prelude_temps(v, temps)),
        _ => {}
    }
}

fn task_write_keys(task: &Task) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(name) = task.get("output_name").and_then(Value::as_str) {
        out.push(name.to_string());
    }
    if task.get("assign").and_then(Value::as_bool) == Some(true) {
        if let Some(name) = task.get("output_name").and_then(Value::as_str) {
            out.push(name.to_string());
        }
    }
    if task.get("cmd").and_then(Value::as_str) == Some("declared_proc") {
        if let Some(arr) = task.get("write_keys").and_then(Value::as_array) {
            out.extend(
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string),
            );
        }
    }
    if task.get("cmd").and_then(Value::as_str) == Some("call_proc") {
        if let Some(arr) = task.get("outputs").and_then(Value::as_array) {
            out.extend(
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string),
            );
        }
    }
    if let Some(pattern) = task.get("pattern") {
        collect_pattern_binds(pattern, &mut out);
    }
    // `+ = cmd(…)` stores nothing, so it defines nothing.
    out.retain(|key| key != crate::common::DISCARD);
    out
}

/// Why a key name is reserved by interpolation — i.e. why `{key}` would resolve to something other
/// than a value stored under it — or `None` if the name is an ordinary, retrievable key. Precise (a
/// narrower set than `is_dynamic_or_special_key`, which is intentionally broad for definedness): only
/// names that interpolation actually intercepts qualify, so ordinary keys like `ARGUMENT` or `REDO`
/// are never flagged.
fn reserved_key_reason(key: &str) -> Option<&'static str> {
    if capture_index(key).is_some() {
        Some("that name is a capture group (bound only inside a match/replace case)")
    } else if arg_index(key).is_some() {
        Some("that name is a program-argument reference")
    } else if matches!(key, "HH:MM" | "HH:MM:SS") {
        Some("that name is a reserved clock key")
    } else if crate::color::is_style_key(key) {
        Some("that name is a reserved style key")
    } else {
        None
    }
}

/// Flags writes to keys interpolation reserves. Every task a program writes routes its target names
/// through `task_write_keys` (output names, assignment/destructuring targets, proc write annotations,
/// call-proc outputs); a reserved name there stores a value that `{name}` can never read back, so it
/// is almost always a mistake. Recurses over the whole task tree; non-task objects contribute no
/// write keys, so visiting every object is safe.
fn check_reserved_write_keys(value: &Value, diags: &mut Vec<Diagnostic>) {
    match value {
        Value::Object(map) => {
            // `task_write_keys` can list a key more than once (e.g. an `__assign` task carries
            // `output_name` twice); dedup so each reserved write is reported once.
            let mut seen = HashSet::new();
            for key in task_write_keys(map) {
                if !seen.insert(key.clone()) {
                    continue;
                }
                if let Some(reason) = reserved_key_reason(&key) {
                    diags.push(diag(
                        map,
                        format!(
                            "Assigns to '{key}', but {reason}, so '{{{key}}}' would never read it \
                             back — it resolves to that reserved meaning instead. Use a different \
                             key name."
                        ),
                    ));
                }
            }
            for v in map.values() {
                check_reserved_write_keys(v, diags);
            }
        }
        Value::Array(items) => {
            for v in items {
                check_reserved_write_keys(v, diags);
            }
        }
        _ => {}
    }
}

/// A statically-known shape of a value, used to check destructuring patterns before runtime. It
/// is intentionally partial: `ListAny`/`Unknown` mean "can't pin it down", and we only ever emit a
/// diagnostic when the shape is known *and* the pattern provably cannot match it.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Shape {
    /// A fixed-arity list with a known shape per element.
    List(Vec<Shape>),
    /// A list of unknown length (e.g. `text_split`, `chat`'s `tool_calls`).
    ListAny,
    /// An object whose keys (and their shapes) are known.
    Object(Vec<(String, Shape)>),
    Scalar,
    Unknown,
}

impl Shape {
    fn describe(&self) -> String {
        match self {
            Shape::List(elems) => format!("a list of {}", elems.len()),
            Shape::ListAny => "a list".to_string(),
            Shape::Object(fields) => {
                let keys: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
                format!("an object with keys ({})", keys.join(", "))
            }
            Shape::Scalar => "a string".to_string(),
            Shape::Unknown => "a value".to_string(),
        }
    }
}

/// The known output shape of a builtin command (only those with a fixed, useful shape).
fn builtin_output_shape(cmd: &str) -> Shape {
    match cmd {
        "shell" => Shape::Object(vec![
            ("exit_code".to_string(), Shape::Scalar),
            ("stdout".to_string(), Shape::Scalar),
            ("stderr".to_string(), Shape::Scalar),
        ]),
        // `output` is a string for one output or a list for several, so it stays Unknown.
        "chat" => Shape::Object(vec![
            ("reasoning".to_string(), Shape::Scalar),
            ("content".to_string(), Shape::Scalar),
            ("output".to_string(), Shape::Unknown),
            ("n_outputs_done".to_string(), Shape::Scalar),
            ("tool_calls".to_string(), Shape::ListAny),
        ]),
        "text_split" | "list_concat" | "list_append" | "list_remove" | "list_slice" | "shuffle" => Shape::ListAny,
        "math" | "list_join" | "user_input" | "user_edit" | "strip" => Shape::Scalar,
        "range" => Shape::ListAny,
        _ => Shape::Unknown,
    }
}

/// The shape of a literal value used as a destructuring source.
fn shape_of_value(value: &Value) -> Shape {
    match value {
        // A `{xs}...` element makes the length known only at run time.
        Value::Array(items) if items.iter().any(is_spread_element) => Shape::ListAny,
        Value::Array(items) => Shape::List(items.iter().map(shape_of_value).collect()),
        Value::Object(_) if crate::blob::is_ref(value) || crate::interp::is_rich_text(value) => {
            Shape::Scalar
        }
        // So does an `{o}...` entry the keys.
        Value::Object(map) if map.keys().any(|k| k.starts_with(crate::common::SPREAD)) => Shape::Unknown,
        Value::Object(map) => Shape::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), shape_of_value(v)))
                .collect(),
        ),
        // A whole-string interpolation (`{nums}`) or any string carrying one is a reference to a
        // value we can't pin down here, so its shape is unknown — only a literal scalar is `Scalar`.
        Value::String(s) if s.contains('{') => Shape::Unknown,
        _ => Shape::Scalar,
    }
}

/// Whether a list element is a `{xs}...` spread.
fn is_spread_element(item: &Value) -> bool {
    item.as_object().is_some_and(|o| o.len() == 1 && o.contains_key(crate::common::SPREAD))
}

/// A `{x}...` spread into a `kind` ("list" or "object") literal of a value whose type is known not
/// to be one.
fn check_spread(task: &Task, spread: &Value, kind: &str, env: &TypeEnv, diags: &mut Vec<Diagnostic>) {
    let ty = value_type(spread, env);
    let fits = match kind {
        "list" => matches!(ty, Ty::List | Ty::Unknown),
        _ => matches!(ty, Ty::Object(_) | Ty::Unknown),
    };
    if !fits {
        diags.push(diag(
            task,
            format!(
                "'{}...' spreads {} into {}, but it is {}",
                crate::common::pattern_source(spread),
                crate::common::with_article(kind),
                crate::common::with_article(kind),
                crate::common::with_article(ty.actual_name())
            ),
        ));
    }
}

/// The shape the value being destructured is known to have, or `None` when it can only be checked
/// at runtime. A command or function carries the pattern itself, so its own identity says what it
/// produces; `__destructure` handles the rest (a literal, an expression, a proc) and records where
/// its source came from.
fn destructure_source_shape(task: &Task, function_shapes: &HashMap<String, Shape>) -> Option<Shape> {
    if let Some(name) = task.get("function_name").and_then(Value::as_str) {
        return function_shapes.get(name).cloned();
    }
    if let Some(literal) = task.get("source_literal") {
        return Some(shape_of_value(literal));
    }
    match task.get("cmd").and_then(Value::as_str) {
        Some("destructure") | None => None,
        Some(cmd) => Some(builtin_output_shape(cmd)),
    }
}

/// Best-effort result-shape for every user function: the shape it returns, when every
/// `result =` in the body agrees on one known shape. Disagreement, an interpolated source, a
/// a return value bound by destructuring/a proc, or recursion all yield `Unknown` — so a reported
/// mismatch is always real.
fn infer_function_shapes(functions: &HashMap<String, FunctionDef>) -> HashMap<String, Shape> {
    functions
        .keys()
        .map(|name| {
            let mut visiting = HashSet::new();
            (
                name.clone(),
                infer_named_function_shape(name, functions, &mut visiting),
            )
        })
        .collect()
}

fn infer_named_function_shape(
    name: &str,
    functions: &HashMap<String, FunctionDef>,
    visiting: &mut HashSet<String>,
) -> Shape {
    if !visiting.insert(name.to_string()) {
        return Shape::Unknown; // a cycle: give up rather than recurse forever
    }
    let shape = match functions.get(name) {
        Some(func) => {
            let mut shapes = Vec::new();
            collect_result_shapes(&func.body, functions, visiting, &mut shapes);
            combine_shapes(shapes)
        }
        None => Shape::Unknown,
    };
    visiting.remove(name);
    shape
}

/// Collects the shape contributed by each task that calls `return` anywhere in a function body.
fn collect_result_shapes(
    task: &Task,
    functions: &HashMap<String, FunctionDef>,
    visiting: &mut HashSet<String>,
    out: &mut Vec<Shape>,
) {
    if task.get("output_name").and_then(Value::as_str) == Some(crate::common::RETURN_KEY) {
        if task.get("assign").and_then(Value::as_bool) == Some(true) {
            out.push(shape_of_value(task.get("item").unwrap_or(&Value::Null)));
        } else if let Some(cmd) = task.get("cmd").and_then(Value::as_str) {
            if cmd == "call_function" {
                let callee = task.get("function_name").and_then(Value::as_str).unwrap_or("");
                out.push(infer_named_function_shape(callee, functions, visiting));
            } else {
                out.push(builtin_output_shape(cmd));
            }
        } else {
            out.push(Shape::Unknown);
        }
    }
    // A return value reached by destructuring or a proc's outputs is not shaped here.
    if let Some(pattern) = task.get("pattern") {
        let mut binds = Vec::new();
        collect_pattern_binds(pattern, &mut binds);
        if binds.iter().any(|k| k == crate::common::RETURN_KEY) {
            out.push(Shape::Unknown);
        }
    }
    if task.get("cmd").and_then(Value::as_str) == Some("call_proc")
        && key_set(task, "outputs").iter().any(|o| o == crate::common::RETURN_KEY)
    {
        out.push(Shape::Unknown);
    }
    for child in child_branch_tasks(task) {
        collect_result_shapes(&child, functions, visiting, out);
    }
}

/// Joins per-path result shapes: one agreed-upon known shape wins, anything else is `Unknown`.
fn combine_shapes(shapes: Vec<Shape>) -> Shape {
    let mut iter = shapes.into_iter();
    let Some(acc) = iter.next() else {
        return Shape::Unknown;
    };
    let sig = shape_signature(&acc);
    if sig == "?" {
        return Shape::Unknown;
    }
    for shape in iter {
        if shape_signature(&shape) != sig {
            return Shape::Unknown;
        }
    }
    acc
}

// (Shape derives Clone; no hand-written clone needed.)

/// A canonical string for a shape, so shapes can be compared for equality (object keys sorted).
fn shape_signature(shape: &Shape) -> String {
    match shape {
        Shape::Scalar => "s".to_string(),
        Shape::Unknown => "?".to_string(),
        Shape::ListAny => "l*".to_string(),
        Shape::List(elems) => format!(
            "[{}]",
            elems.iter().map(shape_signature).collect::<Vec<_>>().join(",")
        ),
        Shape::Object(fields) => {
            let mut parts: Vec<String> = fields
                .iter()
                .map(|(k, v)| format!("{k}:{}", shape_signature(v)))
                .collect();
            parts.sort();
            format!("{{{}}}", parts.join(","))
        }
    }
}

/// Emits a diagnostic when a destructuring pattern provably cannot match the source shape — the
/// same conditions the runtime would reject, caught at analysis time. Unknown/`ListAny` shapes are
/// left alone (no false positives).
fn validate_pattern_shape(task: &Task, pattern: &Value, shape: &Shape, diags: &mut Vec<Diagnostic>) {
    // A leaf binds the whole value regardless of shape.
    if pattern.get("__bind__").is_some() {
        return;
    }
    if let Some(elems) = pattern.get("__list__").and_then(Value::as_array) {
        match shape {
            Shape::Object(_) | Shape::Scalar => {
                diags.push(diag(
                    task,
                    format!("Destructuring `[…]` expects a list, but the value is {}", shape.describe()),
                ));
            }
            Shape::List(elem_shapes) => validate_list_pattern(task, elems, elem_shapes, diags),
            Shape::ListAny | Shape::Unknown => {}
        }
        return;
    }
    if let Some(fields) = pattern.get("__obj__").and_then(Value::as_object) {
        match shape {
            Shape::List(_) | Shape::ListAny | Shape::Scalar => {
                diags.push(diag(
                    task,
                    format!("Destructuring `(…)` expects an object, but the value is {}", shape.describe()),
                ));
            }
            Shape::Object(known) => {
                let rest = fields.contains_key(crate::common::OBJECT_PATTERN_REST);
                if !rest && known.iter().any(|(k, _)| !fields.contains_key(k)) {
                    diags.push(diag(
                        task,
                        format!(
                            "Destructuring `(…)` names only some keys of {}; add `++` to allow the others",
                            shape.describe()
                        ),
                    ));
                }
                for (key, subpattern) in fields {
                    if key == crate::common::OBJECT_PATTERN_REST {
                        continue;
                    }
                    match known.iter().find(|(k, _)| k == key) {
                        Some((_, field_shape)) => {
                            validate_pattern_shape(task, subpattern, field_shape, diags)
                        }
                        None => diags.push(diag(
                            task,
                            format!(
                                "Destructuring `(…)` names key `{key}`, but the value is {}",
                                shape.describe()
                            ),
                        )),
                    }
                }
            }
            Shape::Unknown => {}
        }
    }
}

fn validate_list_pattern(
    task: &Task,
    elems: &[Value],
    elem_shapes: &[Shape],
    diags: &mut Vec<Diagnostic>,
) {
    match elems.iter().position(|e| e.get("__rest__").is_some()) {
        None => {
            if elems.len() != elem_shapes.len() {
                diags.push(diag(
                    task,
                    format!(
                        "Destructuring expects a list of {} element(s), but the value is a list of {}",
                        elems.len(),
                        elem_shapes.len()
                    ),
                ));
                return;
            }
            for (pat, shape) in elems.iter().zip(elem_shapes) {
                validate_pattern_shape(task, pat, shape, diags);
            }
        }
        Some(rest_at) => {
            let head = &elems[..rest_at];
            let tail = &elems[rest_at + 1..];
            if elem_shapes.len() < head.len() + tail.len() {
                diags.push(diag(
                    task,
                    format!(
                        "Destructuring with `++` expects a list of at least {} element(s), but the value is a list of {}",
                        head.len() + tail.len(),
                        elem_shapes.len()
                    ),
                ));
                return;
            }
            for (pat, shape) in head.iter().zip(&elem_shapes[..head.len()]) {
                validate_pattern_shape(task, pat, shape, diags);
            }
            let tail_start = elem_shapes.len() - tail.len();
            for (pat, shape) in tail.iter().zip(&elem_shapes[tail_start..]) {
                validate_pattern_shape(task, pat, shape, diags);
            }
        }
    }
}

/// Every insert key a destructuring pattern binds (its `__bind__` leaves), in source order.
pub(crate) fn collect_pattern_binds(pattern: &Value, out: &mut Vec<String>) {
    if let Some(name) = pattern.get("__bind__").and_then(Value::as_str) {
        out.push(name.to_string());
    } else if let Some(elems) = pattern.get("__list__").and_then(Value::as_array) {
        for elem in elems {
            collect_pattern_binds(elem, out);
        }
    } else if let Some(fields) = pattern.get("__obj__").and_then(Value::as_object) {
        for sub in fields.values() {
            collect_pattern_binds(sub, out);
        }
    }
}

fn is_dynamic_or_special_key(key: &str) -> bool {
    (!key.is_empty() && key.chars().all(|ch| ch.is_ascii_digit()))
        || key.starts_with("ARG")
        || matches!(key, "HH:MM" | "HH:MM:SS")
        || crate::color::is_style_key(key)
        || key.contains('{')
        || key.contains('}')
}

/// Number of capture groups a pattern binds, in source order: one per `*` (in text, as a list element
/// or object value), per list `**` (a list) and per object `**` (an object); `+` and `++` bind
/// none. Operands of `|` and `!` bind none either (`check_optional_captures`).
fn count_captures(pattern: &Value) -> usize {
    use crate::common::PatternNode;
    match crate::common::pattern_node(pattern) {
        PatternNode::And(terms) => return terms.iter().map(count_captures).sum(),
        PatternNode::Or(_) | PatternNode::Not(_) => return 0,
        PatternNode::Leaf => {}
    }
    match pattern {
        Value::String(s) if s == "*" || s == "**" => 1,
        Value::String(s) => crate::common::wildcard_count(s),
        Value::Array(items) => items.iter().map(count_captures).sum(),
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| match key == crate::common::OBJECT_PATTERN_REST {
                true => usize::from(value.as_str() == Some("**")),
                false => crate::common::wildcard_count(key) + count_captures(value),
            })
            .sum(),
        _ => 0,
    }
}

/// Every capture must be bound whenever its pattern matches, so a `|` operand or a `!` may only use
/// the non-capturing `+` and `++`.
fn check_optional_captures(task: &Task, pattern: &Value, diags: &mut Vec<Diagnostic>) {
    use crate::common::PatternNode;
    fn binds_any(pattern: &Value) -> bool {
        match crate::common::pattern_node(pattern) {
            PatternNode::Or(Value::Array(terms)) => terms.iter().any(binds_any),
            PatternNode::And(terms) => terms.iter().any(binds_any),
            PatternNode::Or(_) => false,
            PatternNode::Not(negated) => binds_any(negated),
            PatternNode::Leaf => count_captures(pattern) > 0 || match pattern {
                Value::Array(items) => items.iter().any(binds_any),
                Value::Object(map) => map.values().any(binds_any),
                _ => false,
            },
        }
    }
    match crate::common::pattern_node(pattern) {
        PatternNode::Or(_) | PatternNode::Not(_) if binds_any(pattern) => {
            let op = if matches!(crate::common::pattern_node(pattern), PatternNode::Not(_)) { "!" } else { "|" };
            diags.push(diag(
                task,
                format!(
                    "'{}' captures inside '{op}', where it may not match, so the capture could be \
                     unset; use '+' and '++' there, and capture with '*' in a pattern joined by '&'",
                    crate::common::pattern_source(pattern)
                ),
            ));
        }
        PatternNode::Or(_) | PatternNode::Not(_) => {}
        PatternNode::And(terms) => terms.iter().for_each(|t| check_optional_captures(task, t, diags)),
        PatternNode::Leaf => match pattern {
            Value::Array(items) => items.iter().for_each(|t| check_optional_captures(task, t, diags)),
            Value::Object(map) => map.values().for_each(|t| check_optional_captures(task, t, diags)),
            _ => {}
        },
    }
}

/// If `key` is a capture-group reference (`1`, `2`, ...), its index.
fn capture_index(key: &str) -> Option<usize> {
    if !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()) {
        key.parse().ok()
    } else {
        None
    }
}

/// If `key` is a program-argument reference (`ARG1`, `ARG2`, ...), its index.
fn arg_index(key: &str) -> Option<usize> {
    let rest = key.strip_prefix("ARG")?;
    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
        rest.parse().ok()
    } else {
        None
    }
}

/// Whether a read key can hold a value given the keys currently defined in scope. A blob size
/// modifier (`img@50%`) references its base key when that base is defined; otherwise `@` is an
/// ordinary key character, so the whole key is looked up unchanged (see `interp::resolve_key_value`).
fn read_key_is_defined(key: &str, defined: &HashSet<String>) -> bool {
    defined.contains(key)
        || key
            .rsplit_once('@')
            .is_some_and(|(base, _)| defined.contains(base))
}

/// Flags any capture-group reference in `keys` whose index exceeds `caps` (the number bound by
/// the enclosing case), including any `{n}` used where no case is in effect (`caps == 0`).
fn check_capture_keys(task: &Task, keys: &[String], caps: usize, diags: &mut Vec<Diagnostic>) {
    for key in keys {
        if let Some(n) = capture_index(key) {
            if n == 0 || n > caps {
                let detail = if caps == 0 {
                    "no enclosing match/replace case binds it".to_string()
                } else {
                    format!("the enclosing case binds only {{1}}..{{{caps}}}")
                };
                diags.push(diag(
                    task,
                    format!(
                        "Interpolates capture group '{{{key}}}', but {detail}, so it can never \
                         be set."
                    ),
                ));
            }
        }
    }
}

/// Validates each `{n}` backreference in a pattern against that pattern's own `*` count. A pattern's
/// numeric keys refer to its own captures (backreferences), not to any enclosing case's captures.
fn check_backref_keys(task: &Task, pattern: &Value, diags: &mut Vec<Diagnostic>) {
    let stars = count_captures(pattern);
    for key in extract_insert_keys(pattern) {
        if let Some(n) = capture_index(&key) {
            if n == 0 || n > stars {
                diags.push(diag(
                    task,
                    format!(
                        "Pattern backreference '{{{key}}}' has no matching '*' — the pattern binds \
                         {stars} capture(s)."
                    ),
                ));
            }
        }
    }
}

/// Checks each `{n}` in a pattern against the capture it names, walking the pattern in the order the
/// matcher binds captures. A capture is bound when the matcher reaches it, except an object's `**`,
/// which holds the keys nothing else claimed and so is bound only once its whole object has matched:
/// a `{n}` inside that object cannot use it. A `{n}...` spreads its capture, so the capture must be
/// a list `**` (into a list) or an object `**` (into an object): the kinds of capture known to hold
/// one. A `*` may hold anything. Indices past the pattern's captures are `check_backref_keys`'s.
fn check_backref_uses(task: &Task, pattern: &Value, diags: &mut Vec<Diagnostic>) {
    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Text,
        Any,
        List,
        Object,
    }
    struct Capture {
        kind: Kind,
        bound: bool,
    }
    fn check_ref(task: &Task, n: usize, caps: &[Capture], diags: &mut Vec<Diagnostic>) {
        if let Some(cap) = n.checked_sub(1).and_then(|i| caps.get(i)) {
            if !cap.bound {
                diags.push(diag(
                    task,
                    format!(
                        "'{{{n}}}' refers to the '**' of an object it is inside; that capture holds \
                         the keys nothing else matched, so it is known only once the whole object \
                         has matched. Use it after that object, e.g. in a later '&' operand."
                    ),
                ));
            }
        }
    }
    fn check_text(task: &Task, text: &str, caps: &mut Vec<Capture>, diags: &mut Vec<Diagnostic>) {
        for key in extract_insert_keys(&Value::String(text.to_string())) {
            if let Some(n) = capture_index(&key) {
                check_ref(task, n, caps, diags);
            }
        }
        let count = match text {
            "*" | "**" => 1,
            _ => crate::common::wildcard_count(text),
        };
        let kind = if text == "*" { Kind::Any } else { Kind::Text };
        caps.extend((0..count).map(|_| Capture { kind, bound: true }));
    }
    fn check_spread(task: &Task, spread: &Value, into: Kind, caps: &[Capture], diags: &mut Vec<Diagnostic>) {
        let Some(n) = spread.as_str().and_then(get_simple_insertkey).and_then(|k| capture_index(&k)) else {
            return;
        };
        let Some(cap) = n.checked_sub(1).and_then(|i| caps.get(i)) else { return };
        check_ref(task, n, caps, diags);
        if cap.bound && cap.kind != into {
            let (what, holds) = match cap.kind {
                Kind::Text => ("a '*' in text", "a string"),
                Kind::Any => ("a '*'", "any value"),
                Kind::List => ("a list '**'", "a list"),
                Kind::Object => ("an object '**'", "an object"),
            };
            let want = if into == Kind::List { "a list" } else { "an object" };
            diags.push(diag(
                task,
                format!(
                    "'{{{n}}}...' spreads capture {n} into {want}, but that capture is {what}, \
                     which holds {holds}. Only a list '**' can be spread into a list pattern and \
                     an object '**' into an object pattern."
                ),
            ));
        }
    }
    fn walk(task: &Task, pattern: &Value, caps: &mut Vec<Capture>, diags: &mut Vec<Diagnostic>) {
        use crate::common::PatternNode;
        match crate::common::pattern_node(pattern) {
            PatternNode::And(terms) => return terms.iter().for_each(|t| walk(task, t, caps, diags)),
            // `|` operands and `!` bind nothing that outlives them, but may read what is bound.
            PatternNode::Or(Value::Array(terms)) => {
                for term in terms {
                    let len = caps.len();
                    walk(task, term, caps, diags);
                    caps.truncate(len);
                }
                return;
            }
            PatternNode::Not(negated) => {
                let len = caps.len();
                walk(task, negated, caps, diags);
                caps.truncate(len);
                return;
            }
            PatternNode::Or(_) => return,
            PatternNode::Leaf => {}
        }
        match pattern {
            Value::String(text) => check_text(task, text, caps, diags),
            Value::Array(items) => {
                for item in items {
                    match (item.get(crate::common::SPREAD).filter(|_| is_spread_element(item)), item.as_str()) {
                        (Some(spread), _) => check_spread(task, spread, Kind::List, caps, diags),
                        (None, Some("**")) => caps.push(Capture { kind: Kind::List, bound: true }),
                        _ => walk(task, item, caps, diags),
                    }
                }
            }
            Value::Object(map) if !is_embedded_expr(map) => {
                let mut rest = None;
                for (key, value) in map {
                    if key == crate::common::OBJECT_PATTERN_REST {
                        if value.as_str() == Some("**") {
                            rest = Some(caps.len());
                            caps.push(Capture { kind: Kind::Object, bound: false });
                        }
                    } else if key.starts_with(crate::common::SPREAD) {
                        check_spread(task, value, Kind::Object, caps, diags);
                    } else {
                        check_text(task, key, caps, diags);
                        // A key's runs are text even when the key is a lone `*`.
                        if key == "*" {
                            if let Some(last) = caps.last_mut() {
                                last.kind = Kind::Text;
                            }
                        }
                        walk(task, value, caps, diags);
                    }
                }
                if let Some(i) = rest {
                    caps[i].bound = true;
                }
            }
            _ => {}
        }
    }
    walk(task, pattern, &mut Vec::new(), diags);
}

/// Validates the capture references of a `@`/`@@`, whether it stands as a statement or sits
/// embedded in an argument. The subject (`item`) sees the enclosing captures; each map's replacement
/// `value` sees only the captures its own patterns bind.
fn check_replace_captures(task: &Task, caps: usize, diags: &mut Vec<Diagnostic>) {
    let mut subject = task.clone();
    subject.remove("maps");
    check_capture_keys(task, &capture_scope_read_keys(&subject), caps, diags);
    check_embedded_captures(&subject, caps, diags);
    if let Some(maps) = task.get("maps").and_then(Value::as_array) {
        for entry in maps {
            let Some(obj) = entry.as_object() else { continue };
            let pattern = obj.get("pattern");
            // A `{n}` in a pattern is a backreference to that pattern's own n-th `*`.
            if let Some(p) = pattern {
                check_backref_keys(task, p, diags);
                check_backref_uses(task, p, diags);
                check_optional_captures(task, p, diags);
            }
            let bound = pattern.map(count_captures).unwrap_or(0);
            if let Some(preludes) = obj.get("preludes").and_then(Value::as_array) {
                let preludes: Vec<Task> =
                    preludes.iter().filter_map(|v| super_task(v).ok()).collect();
                check_capture_groups(&preludes, bound, diags);
            }
            if let Some(v) = obj.get("value") {
                check_capture_keys(task, &extract_insert_keys(v), bound, diags);
            }
        }
    }
}

/// Every `@`/`@@` the parser lowered into one of this task's argument values, in place rather
/// than hoisted (see `is_embedded_expr`). Each is its own capture scope, so a `{n}` inside one is
/// checked against that construct's own patterns, not the host task's.
fn embedded_capture_constructs(task: &Task) -> Vec<Task> {
    fn walk(value: &Value, out: &mut Vec<Task>) {
        match value {
            Value::Object(obj) => {
                let cmd = obj.get("cmd").and_then(Value::as_str).unwrap_or("");
                if is_embedded_expr(obj) && cmd == "replace" {
                    out.push(obj.clone());
                    return;
                }
                for v in obj.values() {
                    walk(v, out);
                }
            }
            Value::Array(items) => {
                for v in items {
                    walk(v, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (key, value) in task {
        if key == "tasks" || key == "cases" || key == "maps" {
            continue;
        }
        walk(value, &mut out);
    }
    out
}

fn check_embedded_captures(task: &Task, caps: usize, diags: &mut Vec<Diagnostic>) {
    for embedded in embedded_capture_constructs(task) {
        check_replace_captures(&embedded, caps, diags);
    }
}

/// A task's read keys for the capture check, with any embedded `@`/`@@` blanked out: those are
/// separate capture scopes, checked by `check_embedded_captures`.
fn capture_scope_read_keys(task: &Task) -> Vec<String> {
    fn blank(value: &mut Value) {
        match value {
            Value::Object(obj) => {
                let cmd = obj.get("cmd").and_then(Value::as_str).unwrap_or("").to_string();
                if is_embedded_expr(obj) && cmd == "replace" {
                    *value = Value::Null;
                    return;
                }
                for v in obj.values_mut() {
                    blank(v);
                }
            }
            Value::Array(items) => {
                for v in items {
                    blank(v);
                }
            }
            _ => {}
        }
    }
    let mut copy = task.clone();
    for (_, value) in copy.iter_mut() {
        blank(value);
    }
    task_read_keys(&copy)
}

/// Validates capture-group references against the captures available at each point. `caps` is the
/// number bound by the innermost enclosing match/replace. Each capturing construct is its
/// own capture scope: its body sees exactly the captures *it* binds — an enclosing construct's
/// captures are cleared, not kept at higher indices — matching the runtime, which clears every `{n}`
/// on entry. Captures also reset to zero at a scoped-proc boundary. A non-capturing nesting (a bare
/// proc) keeps the enclosing captures.
fn check_capture_groups(tasks: &[Task], caps: usize, diags: &mut Vec<Diagnostic>) {
    for task in tasks {
        let cmd = task.get("cmd").and_then(Value::as_str).unwrap_or("");
        match cmd {
            "match" => {
                check_capture_keys(task, &task_read_keys(task), caps, diags);
                if let Some(cases) = task.get("cases").and_then(Value::as_array) {
                    for case in cases {
                        let Some(obj) = case.as_object() else { continue };
                        let pattern = obj.get("pattern");
                        // A `{n}` in a pattern is a backreference to that pattern's own n-th `*`.
                        if let Some(p) = pattern {
                            check_backref_keys(task, p, diags);
                            check_backref_uses(task, p, diags);
                            check_optional_captures(task, p, diags);
                        }
                        let bound = pattern.map(count_captures).unwrap_or(0);
                        if let Some(branch) = obj.get("tasks").and_then(Value::as_array) {
                            let branch: Vec<Task> =
                                branch.iter().filter_map(|v| super_task(v).ok()).collect();
                            // The branch is its own capture scope: only this match's captures, not
                            // the enclosing `caps`.
                            check_capture_groups(&branch, bound, diags);
                        }
                    }
                }
            }
            "replace" => check_replace_captures(task, caps, diags),
            "declared_proc" => {
                check_capture_keys(task, &task_read_keys(task), caps, diags);
                let scoped = task.get("scoped").and_then(Value::as_bool).unwrap_or(false);
                let inner = if scoped { 0 } else { caps };
                if let Some(subtasks) = task.get("tasks").and_then(Value::as_array) {
                    let subtasks: Vec<Task> =
                        subtasks.iter().filter_map(|v| super_task(v).ok()).collect();
                    check_capture_groups(&subtasks, inner, diags);
                }
            }
            _ => {
                check_capture_keys(task, &capture_scope_read_keys(task), caps, diags);
                check_embedded_captures(task, caps, diags);
                if let Some(subtasks) = task.get("tasks").and_then(Value::as_array) {
                    let subtasks: Vec<Task> =
                        subtasks.iter().filter_map(|v| super_task(v).ok()).collect();
                    check_capture_groups(&subtasks, caps, diags);
                }
            }
        }
    }
}

/// Start-up check: `{ARGn}` is only valid when at least `n` positional arguments were supplied.
/// Unlike capture groups and definedness this depends on the actual invocation, so it runs when
/// the program starts (where `argc` is known) rather than during static analysis.
pub fn check_program_arguments(program: &Program, argc: usize) -> Result<()> {
    let mut offenders: std::collections::BTreeSet<usize> = Default::default();
    let mut scan = |value: &Value| {
        for key in extract_insert_keys(value) {
            if let Some(n) = arg_index(&key) {
                if n == 0 || n > argc {
                    offenders.insert(n);
                }
            }
        }
    };
    for task in &program.order {
        scan(&Value::Object(task.clone()));
    }
    for proc in program.named_procs.values() {
        scan(&Value::Object(proc.body.clone()));
    }
    for function in program.functions.values() {
        scan(&Value::Object(function.body.clone()));
    }
    if offenders.is_empty() {
        return Ok(());
    }
    let list = offenders
        .iter()
        .map(|n| format!("{{ARG{n}}}"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(anyhow!(
        "Program references {list}, but only {argc} program argument(s) were provided at \
         start-up."
    ))
}

fn analyze_task_list(
    tasks: &[Task],
    scope_name: &str,
    enclosing_labels: &HashSet<String>,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    completion_args: &Map<String, Value>,
    function_shapes: &HashMap<String, Shape>,
    diags: &mut Vec<Diagnostic>,
) {
    // A `goto` may target a label in its own list or any enclosing list, so the labels in scope
    // here are this list's labels plus everything visible from the lists above. Jumping into a
    // nested or sibling list stays illegal: those labels never enter an ancestor's set. The
    // accumulation is reset at each root (top level, and each named-proc/function body), so a goto
    // cannot cross a proc/function boundary.
    let mut labels = enclosing_labels.clone();
    labels.extend(collect_labels_for_list(tasks, diags));
    for task in tasks {
        validate_task(
            task,
            scope_name,
            &labels,
            default_inserts,
            ctx,
            completion_args,
            function_shapes,
            diags,
        );
        validate_embedded_tasks(
            task,
            scope_name,
            &labels,
            default_inserts,
            ctx,
            completion_args,
            function_shapes,
            diags,
        );
        if let Some(subtasks) = task.get("tasks").and_then(Value::as_array) {
            let subtasks = subtasks
                .iter()
                .filter_map(|v| super_task(v).ok())
                .collect::<Vec<_>>();
            if !subtasks.is_empty() {
                analyze_task_list(
                    &subtasks,
                    scope_name,
                    &labels,
                    default_inserts,
                    ctx,
                    completion_args,
                    function_shapes,
                    diags,
                );
            }
        }
    }
}

/// Validates every call nested in `task`'s argument values (`print(text = list_join(…))`) as the
/// statement it would be. The runtime gives an embedded call its `output_name` when it runs it, so
/// a placeholder stands in for that here. Statement lists (`tasks`, `cases`, `maps`) are analyzed
/// on their own.
#[allow(clippy::too_many_arguments)]
fn validate_embedded_tasks(
    task: &Task,
    scope_name: &str,
    labels: &HashSet<String>,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    completion_args: &Map<String, Value>,
    function_shapes: &HashMap<String, Shape>,
    diags: &mut Vec<Diagnostic>,
) {
    fn collect(value: &Value, out: &mut Vec<Task>) {
        match value {
            Value::Object(obj) if is_embedded_expr(obj) => out.push(obj.clone()),
            Value::Object(obj) => obj.values().for_each(|v| collect(v, out)),
            Value::Array(items) => items.iter().for_each(|v| collect(v, out)),
            _ => {}
        }
    }
    let mut embedded = Vec::new();
    for (key, value) in task {
        if !matches!(key.as_str(), "tasks" | "cases" | "maps") {
            collect(value, &mut embedded);
        }
    }
    for mut inner in embedded {
        inner.remove("__expr");
        inner
            .entry("output_name".to_string())
            .or_insert_with(|| Value::String(format!("{}expr", crate::common::GENERATED_MARK)));
        validate_task(&inner, scope_name, labels, default_inserts, ctx, completion_args, function_shapes, diags);
        validate_embedded_tasks(&inner, scope_name, labels, default_inserts, ctx, completion_args, function_shapes, diags);
    }
}

fn validate_task(
    task: &Task,
    scope_name: &str,
    labels: &HashSet<String>,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    completion_args: &Map<String, Value>,
    function_shapes: &HashMap<String, Shape>,
    diags: &mut Vec<Diagnostic>,
) {
    // A `{ … }` block in a value is a statement list of its own, and its own label scope: a goto
    // cannot leave an expression.
    for block in split_value_blocks(task).1 {
        let tasks: Vec<Task> = block.get("tasks").and_then(Value::as_array).into_iter().flatten().filter_map(|v| super_task(v).ok()).collect();
        analyze_task_list(&tasks, scope_name, &HashSet::new(), default_inserts, ctx, completion_args, function_shapes, diags);
    }
    if is_assign_task(task) {
        require_fields(task, &["item", "output_name"], diags);
        require_string(task, "output_name", default_inserts, ctx, diags);
        if task.get("cmd").is_some() {
            diags.push(diag(
                task,
                "Assignment task must not also specify 'cmd'".to_string(),
            ));
        }
        return;
    }

    let cmd = match task.get("cmd").and_then(Value::as_str) {
        Some(c) => c,
        None => {
            diags.push(diag(task, "Task missing 'cmd' string".to_string()));
            return;
        }
    };

    match cmd {
        "print" => {
            require_fields(task, &["text"], diags);
            require_raw_text(task, "text", default_inserts, ctx, diags);
            // Color is no longer a `print` argument — use inline style keys in the text instead
            // (`{RED}…{RESET}`, `{#FFAA00}…`). See `crate::color::style_ansi`.
        }
        "clear" => {}
        "sleep" => {
            require_fields(task, &["seconds"], diags);
            require_number_or_string(task, "seconds", default_inserts, ctx, diags);
        }
        "unescape" => {
            require_fields(task, &["item", "output_name"], diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        "write" => {
            require_fields(task, &["item", "path"], diags);
            require_string(task, "path", default_inserts, ctx, diags);
        }
        "show_inserts" => {}
        "shuffle" => {
            require_fields(task, &["list", "output_name"], diags);
            require_array(task, "list", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        "random_choice" => {
            require_fields(task, &["list", "output_name"], diags);
            require_array(task, "list", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
            if let Some(list) = get_static_array(task.get("list"), default_inserts, ctx) {
                if list.is_empty() {
                    diags.push(diag(task, "random_choice list is empty".to_string()));
                }
            }
        }
        "list_join" => {
            require_fields(task, &["list", "output_name"], diags);
            require_array(task, "list", default_inserts, ctx, diags);
            // `before`, `between`, and `after` are optional (each defaults to "");
            // only type-check them when present.
            for field in ["before", "between", "after"] {
                if task.contains_key(field) {
                    require_string(task, field, default_inserts, ctx, diags);
                }
            }
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        "text_split" => {
            require_fields(task, &["item", "between", "output_name"], diags);
            require_string(task, "item", default_inserts, ctx, diags);
            require_string(task, "between", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
            if let Some(between) = task.get("between").and_then(Value::as_str) {
                if between.is_empty() {
                    diags.push(diag(
                        task,
                        "text_split.between must not be empty".to_string(),
                    ));
                }
            }
        }
        "range" => {
            require_fields(task, &["from", "to", "output_name"], diags);
            require_int_or_string(task, "from", default_inserts, ctx, diags);
            require_int_or_string(task, "to", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
            // A literal bound is evaluated now, as the runtime would.
            for field in ["from", "to"] {
                if let Some(Value::String(raw)) = task.get(field) {
                    if !raw.contains('{') {
                        if let Err(e) = crate::math::eval_math_int(&Map::new(), raw, ctx) {
                            diags.push(diag(task, format!("range: '{field}' must be a whole number: {e:#}")));
                        }
                    }
                }
            }
        }
        "strip" => {
            require_fields(task, &["text", "output_name"], diags);
            require_string(task, "text", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
            // `chars` is optional (defaults to all whitespace); type-check it only when present.
            if task.contains_key("chars") {
                require_string(task, "chars", default_inserts, ctx, diags);
            }
        }
        "list_concat" => {
            require_fields(task, &["lists", "output_name"], diags);
            require_array(task, "lists", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
            if let Some(arr) = get_static_array(task.get("lists"), default_inserts, ctx) {
                for item in arr {
                    if item.as_array().is_some() {
                        continue;
                    }
                    if is_simple_interpolation(&item) {
                        continue;
                    }
                    if let Some(resolved) = resolve_simple_value(&item, default_inserts, ctx) {
                        if resolved.as_array().is_some() {
                            continue;
                        }
                    }
                    diags.push(diag(
                        task,
                        "list_concat.lists must contain only arrays or simple interpolations"
                            .to_string(),
                    ));
                    break;
                }
            }
        }
        "list_append" => {
            require_fields(task, &["list", "item", "output_name"], diags);
            require_array(task, "list", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        "list_remove" => {
            require_fields(task, &["list", "item", "output_name"], diags);
            require_array(task, "list", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        "list_index" => {
            require_fields(task, &["list", "index", "output_name"], diags);
            require_array(task, "list", default_inserts, ctx, diags);
            require_int_or_string(task, "index", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
            if let Some(list) = get_static_array(task.get("list"), default_inserts, ctx) {
                if let Some(idx) = literal_int(task.get("index")) {
                    if idx == 0 {
                        diags.push(diag(
                            task,
                            "list_index index 0 is invalid (1-based)".to_string(),
                        ));
                    } else if is_index_out_of_bounds(idx, list.len()) {
                        diags.push(diag(task, "list_index index out of bounds".to_string()));
                    }
                }
            }
        }
        "list_slice" => {
            require_fields(
                task,
                &["list", "from_index", "to_index", "output_name"],
                diags,
            );
            require_array(task, "list", default_inserts, ctx, diags);
            require_int_or_string(task, "from_index", default_inserts, ctx, diags);
            require_int_or_string(task, "to_index", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
            if let Some(list) = get_static_array(task.get("list"), default_inserts, ctx) {
                if let Some(from_idx) = literal_int(task.get("from_index")) {
                    if from_idx == 0 {
                        diags.push(diag(
                            task,
                            "list_slice from_index 0 is invalid (1-based)".to_string(),
                        ));
                    } else if is_index_out_of_bounds(from_idx, list.len()) {
                        diags.push(diag(
                            task,
                            "list_slice from_index out of bounds".to_string(),
                        ));
                    }
                }
                if let Some(to_idx) = literal_int(task.get("to_index")) {
                    if to_idx != 0 && is_index_out_of_bounds(to_idx, list.len()) {
                        diags.push(diag(task, "list_slice to_index out of bounds".to_string()));
                    }
                }
            }
        }
        "user_input" => {
            require_fields(task, &["prompt", "output_name"], diags);
            require_raw_text(task, "prompt", default_inserts, ctx, diags);
            require_string(task, "default", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        // `left < prompt`, decided at run time: `left` is a list (a choice) or text (a default).
        c if c == crate::common::INPUT_CMD => {
            require_fields(task, &["left", "prompt", "output_name"], diags);
            require_raw_text(task, "prompt", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        "user_edit" => {
            require_fields(task, &["item", "output_name"], diags);
            require_string(task, "item", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        "user_choice" => {
            require_fields(task, &["output_name"], diags);
            // Both `list` and `description` are optional, defaulting to [] and "" respectively;
            // only type-check them when present.
            if task.contains_key("list") {
                require_array(task, "list", default_inserts, ctx, diags);
            }
            if task.contains_key("description") {
                require_raw_text(task, "description", default_inserts, ctx, diags);
            }
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        "await_insert" | "await_empty" => {
            require_fields(task, &["name"], diags);
            require_string(task, "name", default_inserts, ctx, diags);
        }
        "label" => {
            require_fields(task, &["name"], diags);
            require_string(task, "name", default_inserts, ctx, diags);
        }
        "goto" => {
            require_fields(task, &["name"], diags);
            require_string(task, "name", default_inserts, ctx, diags);
            if let Some(target) = task.get("name").and_then(Value::as_str) {
                if is_literal_no_braces(target) && target != "CONTINUE" && !labels.contains(target)
                {
                    diags.push(diag(
                        task,
                        format!(
                            "goto target '{target}' not found in {scope_name} or any enclosing scope"
                        ),
                    ));
                }
            }
        }
        "match" => {
            require_fields(task, &["text", "cases"], diags);
            // The subject is a string template, or a list or object literal (`[ {a}, {b} ]`,
            // `( foo = {a} )`) matched structurally against the case patterns.
            let literal = |v: &Value| v.is_array() || v.as_object().is_some_and(|o| !is_embedded_expr(o));
            if let Some(subject) = task.get("text").filter(|v| literal(v)) {
                check_string_leaves(task, subject, diags);
            } else {
                require_string(task, "text", default_inserts, ctx, diags);
            }
            require_array(task, "cases", default_inserts, ctx, diags);
            if let Some(cases) = task.get("cases").and_then(Value::as_array) {
                if cases.is_empty() {
                    diags.push(diag(task, "match cases must not be empty".to_string()));
                }
                if let Some(text) = task.get("text").and_then(Value::as_str) {
                    ensure_balanced_interpolation(task, "text", text, diags);
                }
                let mut literal_patterns: Vec<String> = Vec::new();
                for case in cases {
                    let obj = match case.as_object() {
                        Some(o) => o,
                        None => {
                            diags.push(diag(task, "match cases must be objects".to_string()));
                            continue;
                        }
                    };
                    let Some(pattern) = obj.get("pattern") else {
                        diags.push(diag(task, "match case has no pattern".to_string()));
                        continue;
                    };
                    {
                        // A top-level literal string pattern feeds the exhaustiveness check
                        // below; list patterns only get their string leaves balance-checked.
                        match pattern {
                            Value::String(p) => {
                                ensure_balanced_interpolation(task, "match pattern", p, diags);
                                if is_literal_no_braces(p) {
                                    literal_patterns.push(p.to_string());
                                }
                            }
                            Value::Array(_) | Value::Object(_) => {
                                check_string_leaves(task, pattern, diags);
                            }
                            Value::Number(_) | Value::Bool(_) | Value::Null => {}
                        }
                    }
                    let branch_tasks = match obj.get("tasks").and_then(Value::as_array) {
                        Some(tasks) => tasks,
                        None => {
                            diags.push(diag(task, "match case tasks must be arrays".to_string()));
                            continue;
                        }
                    };
                    for branch_task in branch_tasks {
                        let Some(branch_task) = branch_task.as_object() else {
                            diags.push(diag(
                                task,
                                "match case tasks must be task objects".to_string(),
                            ));
                            continue;
                        };
                        validate_task(
                            branch_task,
                            scope_name,
                            labels,
                            default_inserts,
                            ctx,
                            completion_args,
                            function_shapes,
                            diags,
                        );
                    }
                }
                if let Some(text) = task.get("text").and_then(Value::as_str) {
                    if is_literal_no_braces(text) && !literal_patterns.is_empty() {
                        let mut matched = false;
                        for pattern in &literal_patterns {
                            if wildcard_match(pattern, text) {
                                matched = true;
                                break;
                            }
                        }
                        if !matched {
                            diags.push(diag(
                                task,
                                format!("match has no branch for literal text '{text}'"),
                            ));
                        }
                    }
                }
            }
        }
        "replace" => {
            let kind = "replacement";
            require_fields(task, &["item", "output_name", "maps"], diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
            require_array(task, "maps", default_inserts, ctx, diags);
            if let Some(maps) = task.get("maps").and_then(Value::as_array) {
                for entry in maps {
                    let obj = match entry.as_object() {
                        Some(o) => o,
                        None => {
                            diags.push(diag(task, format!("{kind} rules must be objects")));
                            continue;
                        }
                    };
                    match (obj.get("pattern"), obj.get("value")) {
                        (Some(pattern), Some(value)) => {
                            check_string_leaves(task, pattern, diags);
                            check_string_leaves(task, value, diags);
                        }
                        _ => diags.push(diag(
                            task,
                            format!("{kind} rules must have a 'pattern' and a 'value'"),
                        )),
                    }
                }
            }
        }
        "proc" | "parallel_wait" | "parallel_race" => {
            require_fields(task, &["tasks"], diags);
            require_task_array(task, "tasks", default_inserts, ctx, diags);
        }
        "parallel_one_sided" => {
            require_fields(task, &["tasks", "racer"], diags);
            require_task_array(task, "tasks", default_inserts, ctx, diags);
        }
        "declared_proc" => {
            require_fields(
                task,
                &["tasks", "read_keys", "write_keys", "scoped", "atom", "loop"],
                diags,
            );
            require_task_array(task, "tasks", default_inserts, ctx, diags);
            require_array(task, "read_keys", default_inserts, ctx, diags);
            require_array(task, "write_keys", default_inserts, ctx, diags);
        }
        "call_proc" => {
            require_fields(task, &["proc_name", "inputs", "outputs"], diags);
            require_string(task, "proc_name", default_inserts, ctx, diags);
            require_array(task, "inputs", default_inserts, ctx, diags);
            require_array(task, "outputs", default_inserts, ctx, diags);
        }
        "call_function" => {
            require_fields(task, &["function_name", "args", "output_name"], diags);
            require_string(task, "function_name", default_inserts, ctx, diags);
            require_object(task, "args", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        "delete" | "delete_except" => {
            require_fields(task, &["wildcards"], diags);
            require_array(task, "wildcards", default_inserts, ctx, diags);
        }
        "math" => {
            if !task.contains_key("output_name") {
                diags.push(diag(task, "'#(…)' computes a value; use it, e.g. 'x = #(…)'".to_string()));
            }
            if let Some(source) = task.get("expression").and_then(Value::as_str) {
                if let Err(e) = crate::math::parse_expression(source) {
                    diags.push(diag(task, format!("#({source}): {e:#}")));
                }
            }
        }
        "set_index" => require_fields(task, &["current", "path", "output_name"], diags),
        "chat" => {
            require_string(task, "output_name", default_inserts, ctx, diags);
            validate_voice_sample_path(task, ctx, diags);
            // `generation_args` sets chat arguments globally, so the conversation may come from the
            // call, those defaults, or a mix; validate the merged result. `eff` carries the task's
            // `line`, so diagnostics still point at the call site.
            let eff = crate::chat::effective_chat_args(task, completion_args);
            check_voice_speed(&eff, task, diags);
            if let Some(flag) = eff.get("enable_tts").and_then(Value::as_str) {
                if !flag.contains('{') && flag != "true" && flag != "false" {
                    diags.push(diag(
                        task,
                        format!("chat: enable_tts must be 'true' or 'false', got '{flag}'"),
                    ));
                }
            }
            let has_messages = eff.get("messages").is_some();
            let has_prompt = eff.get("prompt").is_some();
            if !has_messages && !has_prompt {
                diags.push(diag(
                    task,
                    "chat requires either 'messages' or 'prompt' (set on the call or in \
                     generation_args)"
                        .to_string(),
                ));
            }
            if has_messages && has_prompt {
                diags.push(diag(
                    task,
                    "chat cannot combine 'messages' with 'prompt' shorthand".to_string(),
                ));
            }
            if has_messages && eff.get("system").is_some() {
                diags.push(diag(
                    task,
                    "chat cannot combine 'messages' with 'system' shorthand".to_string(),
                ));
            }
            if has_messages {
                require_array(&eff, "messages", default_inserts, ctx, diags);
                if let Some(msgs) = get_static_array(eff.get("messages"), default_inserts, ctx) {
                    for (index, msg) in msgs.iter().enumerate() {
                        let Some(obj) = msg.as_object() else { continue };
                        check_chat_message_keys(task, obj, index, diags);
                        if let Some(content) = obj.get("content").and_then(Value::as_str) {
                            ensure_balanced_interpolation(
                                task,
                                "chat.messages.content",
                                content,
                                diags,
                            );
                        }
                    }
                }
            }
            if has_prompt {
                require_string(&eff, "prompt", default_inserts, ctx, diags);
                if let Some(prompt) = eff.get("prompt").and_then(Value::as_str) {
                    ensure_balanced_interpolation(task, "chat.prompt", prompt, diags);
                }
            }
            if eff.get("system").is_some() {
                require_string(&eff, "system", default_inserts, ctx, diags);
                if let Some(system) = eff.get("system").and_then(Value::as_str) {
                    ensure_balanced_interpolation(task, "chat.system", system, diags);
                }
            }
        }
        "speak" => {
            require_fields(task, &["text"], diags);
            require_raw_text(task, "text", default_inserts, ctx, diags);
            // Voice settings may come from `generation_args`; `eff` carries the task's `line`.
            let mut eff = task.clone();
            eff.extend(crate::chat::speak_defaults(task, completion_args));
            check_voice_speed(&eff, task, diags);
            if eff.contains_key("voice_sample_path") {
                require_string(&eff, "voice_sample_path", default_inserts, ctx, diags);
                validate_voice_sample_path(&eff, ctx, diags);
            } else if speaks_literal_text(task) {
                // There is no default voice. Text that interpolates might turn out to be nothing but
                // audio blobs, which need no voice — that case is caught when it runs.
                diags.push(diag(
                    task,
                    "speak: text to speak needs a voice_sample_path — the reference .wav whose \
                     voice is cloned"
                        .to_string(),
                ));
            }
        }
        "shell" => {
            require_fields(task, &["command", "output_name"], diags);
            require_string(task, "command", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        "open" => {
            require_fields(task, &["uri", "output_name"], diags);
            require_string(task, "uri", default_inserts, ctx, diags);
            require_string(task, "output_name", default_inserts, ctx, diags);
        }
        "destructure" => {
            require_fields(task, &["source", "pattern"], diags);
        }
        _ => diags.push(diag(task, format!("Unknown cmd '{cmd}'"))),
    }

    // A destructuring pattern is checked wherever it sits: on the command or function that
    // produces the value, or on the `__destructure` that unpacks a value from anywhere else.
    if let (Some(pattern), Some(shape)) = (
        task.get("pattern"),
        destructure_source_shape(task, function_shapes),
    ) {
        validate_pattern_shape(task, pattern, &shape, diags);
    }

    check_unknown_args(task, cmd, diags);
}

/// Structural keys the parser attaches to every command task, independent of the command.
const UNIVERSAL_TASK_KEYS: &[&str] = &["cmd", "line", "output_name", "pattern"];

/// Flags arguments a command doesn't recognize, so a typo'd or stale key is a clear error instead of
/// being silently ignored. Only commands with a *closed* argument set are checked; passthrough or
/// parser-generated tasks (chat forwards arbitrary LLM params; `proc`/`__proc`/… are internal)
/// return `None` from `recognized_fields` and are skipped.
fn check_unknown_args(task: &Task, cmd: &str, diags: &mut Vec<Diagnostic>) {
    let Some(allowed) = recognized_fields(cmd) else {
        return;
    };
    for key in task.keys() {
        if UNIVERSAL_TASK_KEYS.contains(&key.as_str()) || allowed.contains(&key.as_str()) {
            continue;
        }
        let mut valid: Vec<&str> = allowed.to_vec();
        valid.sort_unstable();
        diags.push(diag(
            task,
            format!(
                "{cmd}: unrecognized argument '{key}'. Valid arguments: {}",
                valid.join(", ")
            ),
        ));
    }
}

/// The complete set of argument keys a command accepts (excluding the universal structural keys in
/// `UNIVERSAL_TASK_KEYS`). `None` means "don't check this command's args" — used for passthrough
/// commands (`chat`) and parser-internal/generated tasks whose fields aren't user-authored.
fn recognized_fields(cmd: &str) -> Option<&'static [&'static str]> {
    let fields: &[&str] = match cmd {
        "print" => &["text"],
        "clear" => &[],
        "sleep" => &["seconds"],
        "unescape" => &["item"],
        "write" => &["item", "path"],
        "show_inserts" => &[],
        "random_choice" => &["list"],
        "shuffle" => &["list"],
        "list_join" => &["list", "before", "between", "after"],
        "text_split" => &["item", "between", "trim_entries", "discard_empty"],
        "strip" => &["text", "chars"],
        "range" => &["from", "to"],
        "list_concat" => &["lists"],
        "list_append" => &["list", "item"],
        "list_remove" => &["list", "item"],
        "list_index" => &["list", "index"],
        "list_slice" => &["list", "from_index", "to_index"],
        "user_input" => &["prompt", "default"],
        c if c == crate::common::INPUT_CMD => &["left", "prompt"],
        "user_edit" => &["item"],
        "user_choice" => &["list", "description"],
        "await_insert" | "await_empty" => &["name"],
        "label" => &["name"],
        "goto" => &["name"],
        "delete" | "delete_except" => &["wildcards"],
        "math" => &["expression"],
        "speak" => &[
            "text",
            "voice_sample_path",
            "voice_transcript_path",
            "tts_instruction",
            "voice_speed",
        ],
        "shell" => &["command", "stdin", "cwd", "timeout", "max_output"],
        "open" => &["uri", "mime"],
        // Passthrough (chat forwards arbitrary generation params) or parser-internal/generated
        // (proc/parallel_*, __proc, __match, __replace, __call_*, __destructure): not checked.
        _ => return None,
    };
    Some(fields)
}

/// The keys a chat message may carry. Anything else was never going to reach the model — a message
/// is rebuilt from these fields alone — so an unrecognized one is a typo worth catching here rather
/// than letting it vanish.
pub(crate) const CHAT_MESSAGE_KEYS: &[&str] =
    &["role", "content", "reasoning", "tool_calls", "tool_call_id"];

fn check_chat_message_keys(
    task: &Task,
    msg: &Map<String, Value>,
    index: usize,
    diags: &mut Vec<Diagnostic>,
) {
    let position = index + 1;
    for key in msg.keys() {
        if !CHAT_MESSAGE_KEYS.contains(&key.as_str()) {
            diags.push(diag(
                task,
                format!(
                    "chat message {position}: unrecognized key '{key}'. Valid keys: {}.",
                    CHAT_MESSAGE_KEYS.join(", ")
                ),
            ));
        }
    }
    // Without a role there is no message: whose turn it is cannot be guessed from the text.
    if !msg.contains_key("role") {
        diags.push(diag(
            task,
            format!("chat message {position} has no 'role'. Every message needs one (system, user, assistant, or tool)."),
        ));
    }
}

/// A literal `voice_speed` must be a positive number, as the runtime requires.
fn check_voice_speed(args: &Map<String, Value>, task: &Task, diags: &mut Vec<Diagnostic>) {
    let Some(raw) = args.get("voice_speed").and_then(Value::as_str) else { return };
    if raw.contains('{') {
        return;
    }
    if crate::stretch_speed(raw).is_none() {
        diags.push(diag(task, format!("voice_speed must be a positive number, got '{raw}'")));
    }
}

fn validate_voice_sample_path(task: &Task, ctx: &ProgramLoadContext, diags: &mut Vec<Diagnostic>) {
    let path = match task.get("voice_sample_path").and_then(Value::as_str) {
        Some(p) if !p.is_empty() => p,
        _ => return,
    };
    if path.contains('{') || path.contains('}') {
        return;
    }
    let resolved = resolve_path(ctx, path);
    if !resolved.exists() {
        diags.push(diag(
            task,
            format!("voice_sample_path does not exist: {}", resolved.display()),
        ));
        return;
    }
    if resolved.is_dir() {
        diags.push(diag(
            task,
            format!("voice_sample_path is a directory: {}", resolved.display()),
        ));
    }
}

fn require_fields(task: &Task, fields: &[&str], diags: &mut Vec<Diagnostic>) {
    for f in fields {
        if !task.contains_key(*f) {
            if *f == "output_name" {
                // A destructuring pattern is an assignment target too — several of them — so a
                // command carrying one has somewhere to put its result.
                if task.contains_key("pattern") {
                    continue;
                }
                // `.ie` source has no `output_name`; it is the assignment target. A missing one
                // means the command was called as a bare statement but produces a value to bind.
                let cmd = task.get("cmd").and_then(Value::as_str).unwrap_or("This command");
                diags.push(diag(
                    task,
                    format!("{cmd} produces an output: assign it (`x = {cmd}(…)`), or discard it with `+ = {cmd}(…)`"),
                ));
            } else {
                diags.push(diag(task, format!("Missing required field '{f}'")));
            }
        }
    }
}

/// An embedded expression is not a literal of any particular shape — what it produces is decided by
/// its command, which `value_type`/`check_arg` already know. The shape guards below let it through
/// so the type check is the one that speaks.
fn defers_to_type_check(value: &Value) -> bool {
    value.as_object().is_some_and(is_embedded_expr)
}

/// A text field its command interpolates itself (`print.text`, `user_input.prompt`, …). A string is
/// checked as a string; any other value stands for itself, as a `{key}` holding it would, and is
/// judged by the type check.
fn require_raw_text(
    task: &Task,
    field: &str,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    diags: &mut Vec<Diagnostic>,
) {
    if task.get(field).is_some_and(Value::is_string) {
        require_string(task, field, default_inserts, ctx, diags);
    }
}

/// How a diagnostic names a command: `print`, or what the construct is written as.
fn command_label(task: &Task) -> String {
    match task.get("cmd").and_then(Value::as_str) {
        Some("math") => "#(".to_string(),
        Some("match") => "?".to_string(),
        Some("replace") => "@".to_string(),
        Some(cmd) => cmd.to_string(),
        None => "this command".to_string(),
    }
}

fn kind_name(value: &Value) -> &'static str {
    match value {
        Value::Array(_) => "list",
        Value::Object(_) if crate::blob::is_ref(value) => "blob",
        Value::Object(_) if crate::interp::is_rich_text(value) => "string with an embedded blob",
        Value::Object(_) => "object",
        _ => "string",
    }
}

/// "print: 'text' needs a string, but is given a list". `resolved` is what an interpolated `v` stands
/// for, when it was resolved from a default insert.
fn mismatch(task: &Task, field: &str, needs: &str, v: &Value, resolved: Option<&Value>) -> Diagnostic {
    let given = match resolved {
        Some(resolved) => format!("{v} is {}", crate::common::with_article(kind_name(resolved))),
        None => format!("is given {}", crate::common::with_article(kind_name(v))),
    };
    diag(task, format!("{}: '{field}' needs {needs}, but {given}", command_label(task)))
}

fn require_string(
    task: &Task,
    field: &str,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    diags: &mut Vec<Diagnostic>,
) {
    if task.get(field).is_some_and(defers_to_type_check) {
        return;
    }
    if let Some(v) = task.get(field) {
        if v.is_string() {
            if let Some(resolved) = resolve_simple_value(v, default_inserts, ctx) {
                if resolved.is_string() {
                    return;
                }
                diags.push(diag(
                    task,
                    format!(
                        "{}: '{field}' needs a string, but {v} is {}",
                        command_label(task),
                        crate::common::with_article(kind_name(&resolved))
                    ),
                ));
                return;
            }
            return;
        }
        diags.push(diag(
            task,
            format!(
                "{}: '{field}' needs a string, but is given {}",
                command_label(task),
                crate::common::with_article(kind_name(v))
            ),
        ));
    }
}

fn require_number_or_string(
    task: &Task,
    field: &str,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    diags: &mut Vec<Diagnostic>,
) {
    if task.get(field).is_some_and(defers_to_type_check) {
        return;
    }
    if let Some(v) = task.get(field) {
        if v.is_string() || v.is_number() {
            return;
        }
        if let Some(resolved) = resolve_simple_value(v, default_inserts, ctx) {
            if resolved.is_string() || resolved.is_number() {
                return;
            }
            diags.push(mismatch(task, field, "a string", v, Some(&resolved)));
            return;
        }
        if is_simple_interpolation(v) {
            return;
        }
        diags.push(mismatch(task, field, "a string", v, None));
    }
}

fn require_int_or_string(
    task: &Task,
    field: &str,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    diags: &mut Vec<Diagnostic>,
) {
    if task.get(field).is_some_and(defers_to_type_check) {
        return;
    }
    if let Some(v) = task.get(field) {
        if v.as_i64().is_some() || v.is_string() {
            return;
        }
        if let Some(resolved) = resolve_simple_value(v, default_inserts, ctx) {
            if resolved.as_i64().is_some() || resolved.is_string() {
                return;
            }
            diags.push(mismatch(task, field, "a whole number", v, Some(&resolved)));
            return;
        }
        if is_simple_interpolation(v) {
            return;
        }
        diags.push(mismatch(task, field, "a whole number", v, None));
    }
}

fn require_array(
    task: &Task,
    field: &str,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    diags: &mut Vec<Diagnostic>,
) {
    if task.get(field).is_some_and(defers_to_type_check) {
        return;
    }
    if let Some(v) = task.get(field) {
        if v.is_array() {
            return;
        }
        if let Some(resolved) = resolve_simple_value(v, default_inserts, ctx) {
            if resolved.is_array() {
                return;
            }
            diags.push(mismatch(task, field, "a list", v, Some(&resolved)));
            return;
        }
        if is_simple_interpolation(v) {
            return;
        }
        diags.push(mismatch(task, field, "a list", v, None));
    }
}

fn require_object(
    task: &Task,
    field: &str,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    diags: &mut Vec<Diagnostic>,
) {
    if task.get(field).is_some_and(defers_to_type_check) {
        return;
    }
    if let Some(v) = task.get(field) {
        if v.is_object() {
            return;
        }
        if let Some(resolved) = resolve_simple_value(v, default_inserts, ctx) {
            if resolved.is_object() {
                return;
            }
            diags.push(mismatch(task, field, "an object", v, Some(&resolved)));
            return;
        }
        if is_simple_interpolation(v) {
            return;
        }
        diags.push(mismatch(task, field, "an object", v, None));
    }
}

fn require_task_array(
    task: &Task,
    field: &str,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    diags: &mut Vec<Diagnostic>,
) {
    if let Some(v) = task.get(field) {
        if let Some(arr) = v.as_array() {
            if arr.iter().any(|t| t.as_object().is_none()) {
                diags.push(diag(
                    task,
                    format!("Field '{field}' must be an array of objects"),
                ));
            }
            return;
        }
        if let Some(resolved) = resolve_simple_value(v, default_inserts, ctx) {
            if let Some(arr) = resolved.as_array() {
                if arr.iter().any(|t| t.as_object().is_none()) {
                    diags.push(diag(
                        task,
                        format!("Field '{field}' must be an array of objects"),
                    ));
                }
                return;
            }
            diags.push(diag(
                task,
                format!("Field '{field}' must be an array of objects"),
            ));
            return;
        }
        if is_simple_interpolation(v) {
            return;
        }
        diags.push(diag(
            task,
            format!("Field '{field}' must be an array of objects"),
        ));
    }
}

fn is_simple_interpolation(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|s| get_simple_insertkey(s))
        .is_some()
}

fn resolve_simple_value(
    value: &Value,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
) -> Option<Value> {
    let key = value.as_str().and_then(get_simple_insertkey)?;
    if key.starts_with("ARG") {
        return None;
    }
    if !matches!(key.as_str(), "HH:MM" | "HH:MM:SS") && !default_inserts.contains_key(&key) {
        return None;
    }
    // Analysis-time constant folding: never error here (definedness is checked separately), so
    // resolve leniently — an undefined key folds to the empty string.
    get_interpdata(default_inserts, &key, ctx, false).ok()
}

fn collect_labels_for_list(tasks: &[Task], diags: &mut Vec<Diagnostic>) -> HashSet<String> {
    let mut labels = HashSet::new();
    for task in tasks {
        if task.get("cmd").and_then(Value::as_str) != Some("label") {
            continue;
        }
        let Some(name) = task.get("name").and_then(Value::as_str) else {
            diags.push(diag(task, "label.name must be a string".to_string()));
            continue;
        };
        if !labels.insert(name.to_string()) {
            diags.push(diag(
                task,
                format!("Label '{name}' is not unique in this task list"),
            ));
        }
    }
    labels
}

fn diag(task: &Task, message: String) -> Diagnostic {
    Diagnostic {
        message,
        label: task
            .get("traceback_label")
            .and_then(Value::as_str)
            .map(|s| s.to_string()),
        line: task.get("line").and_then(Value::as_i64),
    }
}

fn is_assign_task(task: &Task) -> bool {
    task.get("assign").and_then(Value::as_bool) == Some(true)
}

fn super_task(value: &Value) -> Result<Task> {
    value
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("Not a task"))
}

fn scan_braces(s: &str) -> BraceScan {
    let chars: Vec<char> = s.chars().collect();
    let mut depth = 0;
    let mut has_unescaped = false;
    let mut balanced = true;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        // An escaped brace is literal: neither an interpolation nor counted toward balance.
        if ch == crate::common::ESCAPE && matches!(chars.get(i + 1), Some('{') | Some('}')) {
            i += 2;
            continue;
        }
        if ch == '{' {
            has_unescaped = true;
            depth += 1;
        } else if ch == '}' {
            has_unescaped = true;
            if depth == 0 {
                balanced = false;
            } else {
                depth -= 1;
            }
        }
        i += 1;
    }
    if depth != 0 {
        balanced = false;
    }
    BraceScan {
        balanced,
        has_unescaped,
    }
}

#[derive(Debug, Clone, Copy)]
struct BraceScan {
    balanced: bool,
    has_unescaped: bool,
}

/// Recursively balance-checks the string leaves of a (possibly nested) list pattern or
/// replacement value.
fn check_string_leaves(task: &Task, pattern: &Value, diags: &mut Vec<Diagnostic>) {
    match pattern {
        Value::String(p) => ensure_balanced_interpolation(task, "match pattern", p, diags),
        Value::Array(items) => {
            for item in items {
                check_string_leaves(task, item, diags);
            }
        }
        Value::Number(_) | Value::Bool(_) | Value::Null => {}
        // Object pattern: balance-check the string leaves of each value pattern.
        Value::Object(map) => {
            for value in map.values() {
                check_string_leaves(task, value, diags);
            }
        }
    }
}

fn is_literal_no_braces(s: &str) -> bool {
    let scan = scan_braces(s);
    scan.balanced && !scan.has_unescaped
}

fn ensure_balanced_interpolation(task: &Task, field: &str, s: &str, diags: &mut Vec<Diagnostic>) {
    let scan = scan_braces(s);
    if !scan.balanced {
        diags.push(diag(
            task,
            format!("Field '{field}' has malformed interpolation (uneven braces)"),
        ));
    }
    if extract_insert_keys(&Value::String(s.to_string()))
        .iter()
        .any(|k| k.is_empty())
    {
        diags.push(diag(
            task,
            format!("Field '{field}' contains an empty interpolation key"),
        ));
    }
}

fn get_static_array(
    value: Option<&Value>,
    default_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
) -> Option<Vec<Value>> {
    let v = value?;
    if let Some(arr) = v.as_array() {
        return Some(arr.clone());
    }
    if let Some(resolved) = resolve_simple_value(v, default_inserts, ctx) {
        if let Some(arr) = resolved.as_array() {
            return Some(arr.clone());
        }
    }
    None
}

fn literal_int(value: Option<&Value>) -> Option<i64> {
    value?.as_i64()
}

fn is_index_out_of_bounds(idx: i64, len: usize) -> bool {
    let len_i = len as i64;
    if idx > 0 {
        let pos = idx - 1;
        pos < 0 || pos >= len_i
    } else if idx < 0 {
        let pos = len_i + idx;
        pos < 0 || pos >= len_i
    } else {
        true
    }
}

// ---------------------------------------------------------------------------
// Type/flow analysis
// ---------------------------------------------------------------------------
//
// The value model is two types: strings and lists. `Ty::Unknown` is the lattice top — "we
// can't prove which" — and is what keeps this analysis free of false positives: we only emit
// a diagnostic when both the expected and the actual type are known *and* they disagree.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ty {
    Str,
    List,
    /// An object of a known shape (`intern_shape`). Accepted wherever `Unknown` is: it adds no type
    /// errors of its own, and carries the shape for the checks that read it (`check_match_patterns`).
    Object(ShapeId),
    /// A blob reference (image or other binary) produced by `open`. On its own it can be displayed
    /// or sent in a `chat` message; embedded in surrounding text it produces `Text`.
    Blob,
    /// Text carrying one or more embedded blobs (e.g. `prompt = "look at this {img}"`). A plain
    /// string is a special case with no blobs, so `Str` is accepted wherever `Text` is. It can be
    /// displayed, sent to `chat`, or interpolated into more text, but has no pure-string form, so a
    /// field that needs plain text (`math`, `write.path`, …) rejects it.
    Text,
    Unknown,
}

impl Ty {
    /// How a *required* type reads in a diagnostic. A field that accepts `Text` accepts a plain
    /// string too, so it just "needs a string"; the embedded-blob detail only matters for the
    /// value actually supplied (see `actual_name`).
    fn name(self) -> &'static str {
        match self {
            Ty::Str | Ty::Text => "string",
            Ty::List => "list",
            Ty::Object(_) => "object",
            Ty::Blob => "blob",
            Ty::Unknown => "value",
        }
    }

    /// How a *supplied* value's type reads in a diagnostic — distinguishes rich text from a plain
    /// string so the reason a pure-text field rejected it is clear.
    fn actual_name(self) -> &'static str {
        match self {
            Ty::Text => "string with an embedded blob",
            other => other.name(),
        }
    }

    /// Whether a value of type `self` is accepted where `expected` is required. `Str` and `Blob`
    /// both satisfy `Text`: plain text is rich text with no blobs, and a bare blob is rich text with
    /// no surrounding runs — so a lone image is displayable (`print`) and sendable (`chat`) just like
    /// text carrying one. Neither relation reverses: rich text and blobs have no plain-string form,
    /// so a field that needs `Str` (`math`, `write.path`, …) still rejects them. `Unknown` satisfies
    /// anything (we could not prove a conflict).
    fn satisfies(self, expected: Ty) -> bool {
        self == expected
            || matches!(self, Ty::Unknown | Ty::Object(_))
            || matches!(expected, Ty::Unknown | Ty::Object(_))
            || (matches!(self, Ty::Str | Ty::Blob) && expected == Ty::Text)
    }
}

/// The output type of an `open` call, when statically determinable: a literal `uri` whose
/// type resolves from the `mime` override or the extension. Because `open` returns an `Error: …`
/// string on an expected I/O failure, the result is the success type *joined with* a string —
/// text-class stays a plain string, while image/other widens to `Text` (a blob or an error string).
/// A dynamic uri or unknown extension stays `Unknown`.
fn open_output_type(task: &Task) -> Ty {
    let uri = match task.get("uri").and_then(Value::as_str) {
        Some(u) if !u.contains('{') => u,
        _ => return Ty::Unknown,
    };
    let mime = task
        .get("mime")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| crate::blob::infer_mime_from_uri(uri));
    match mime {
        Some(m) => match crate::blob::classify_mime(&m) {
            crate::blob::MimeClass::Text => Ty::Str,
            _ => join(Ty::Blob, Ty::Str),
        },
        None => Ty::Unknown,
    }
}

/// Least upper bound. Equal types meet at themselves; `Str`, `Text`, and `Blob` all meet at `Text`
/// (their common supertype — a value that is plain text on one path and a blob/rich text on another
/// is usable only where rich text is, *not* where a plain string is required); anything else widens
/// to `Unknown`.
fn join(a: Ty, b: Ty) -> Ty {
    let textual = |t: Ty| matches!(t, Ty::Str | Ty::Text | Ty::Blob);
    match (a, b) {
        _ if a == b => a,
        (x, y) if textual(x) && textual(y) => Ty::Text,
        _ => Ty::Unknown,
    }
}

/// Maps insert keys to the type they provably hold at the current program point. A key that
/// is absent is treated as `Unknown` (it might have been set on a path we cannot see), never
/// as a definite string.
type TypeEnv = HashMap<String, Ty>;

/// A `Shape` interned for `Ty::Object`, which has to stay `Copy`. Equal shapes share an id, so two
/// paths that assign the same shape still agree when their environments merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShapeId(usize);

thread_local! {
    static SHAPES: std::cell::RefCell<Vec<Shape>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn intern_shape(shape: Shape) -> ShapeId {
    SHAPES.with(|shapes| {
        let mut shapes = shapes.borrow_mut();
        let id = shapes.iter().position(|s| *s == shape).unwrap_or_else(|| {
            shapes.push(shape);
            shapes.len() - 1
        });
        ShapeId(id)
    })
}

fn interned_shape(id: ShapeId) -> Shape {
    SHAPES.with(|shapes| shapes.borrow()[id.0].clone())
}

/// The type of a value of `shape`: an object keeps its shape, anything else is `Unknown` here.
fn object_type(shape: Shape) -> Ty {
    match shape {
        Shape::Object(_) => Ty::Object(intern_shape(shape)),
        _ => Ty::Unknown,
    }
}

fn seed_env(default_inserts: &Map<String, Value>) -> TypeEnv {
    default_inserts
        .iter()
        .map(|(k, v)| (k.clone(), literal_type(v)))
        .collect()
}

fn literal_type(v: &Value) -> Ty {
    match v {
        Value::Array(_) => Ty::List,
        Value::String(_) | Value::Number(_) | Value::Bool(_) => Ty::Str,
        Value::Object(_) if crate::blob::is_ref(v) => Ty::Blob,
        Value::Object(_) if crate::interp::is_rich_text(v) => Ty::Text,
        Value::Object(_) | Value::Null => Ty::Unknown,
    }
}

fn type_of_key(key: &str, env: &TypeEnv) -> Ty {
    if is_dynamic_or_special_key(key) {
        return Ty::Unknown;
    }
    env.get(key).copied().unwrap_or(Ty::Unknown)
}

/// The runtime type a field value will have after interpolation. A whole-string `{key}`
/// passes the key's value through unchanged (so it keeps the key's type); anything with
/// surrounding text resolves to a string; an array literal is a list. Pure inference, no
/// diagnostics. A list or object in text becomes text.
fn value_type(value: &Value, env: &TypeEnv) -> Ty {
    match value {
        Value::Array(_) => Ty::List,
        Value::String(s) => match get_simple_insertkey(s) {
            // A whole-string `{key}` passes the key's value through unchanged.
            Some(key) => type_of_key(&key, env),
            // Surrounding text: a string normally, but rich text if it embeds a blob (or another
            // rich-text value). A list or object here is written as its source.
            None => {
                if extract_insert_keys(value)
                    .iter()
                    .any(|k| matches!(type_of_key(k, env), Ty::Blob | Ty::Text))
                {
                    Ty::Text
                } else {
                    Ty::Str
                }
            }
        },
        Value::Object(_) if crate::blob::is_ref(value) => Ty::Blob,
        Value::Object(_) if crate::interp::is_rich_text(value) => Ty::Text,
        // An expression in value position (`print(text = list_join(…))`) is replaced at runtime by
        // what its command produces, so it types as that command's output.
        Value::Object(obj) if is_embedded_expr(obj) => embedded_expr_type(obj, env),
        Value::Object(_) => object_type(shape_of_value(value)),
        Value::Null => Ty::Unknown,
        Value::Number(_) | Value::Bool(_) => Ty::Str,
    }
}

/// Walks a field value and flags each `{x}...` whose value is known not to be what it spreads into
/// (`check_spread`). A list or object interpolated into surrounding text is fine: it is written as
/// its one-line source (`interp::value_to_string`).
fn check_spreads(task: &Task, value: &Value, env: &TypeEnv, diags: &mut Vec<Diagnostic>) {
    match value {
        Value::Array(items) => {
            for item in items {
                match item.get(crate::common::SPREAD).filter(|_| is_spread_element(item)) {
                    Some(spread) => check_spread(task, spread, "list", env, diags),
                    None => check_spreads(task, item, env, diags),
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                match k.starts_with(crate::common::SPREAD) {
                    true => check_spread(task, v, "object", env, diags),
                    false => check_spreads(task, v, env, diags),
                }
            }
        }
        _ => {}
    }
}

fn check_arg(
    expected: Ty,
    value: &Value,
    env: &TypeEnv,
    field: &str,
    task: &Task,
    diags: &mut Vec<Diagnostic>,
) {
    if expected == Ty::Unknown {
        return;
    }
    let actual = value_type(value, env);
    if !actual.satisfies(expected) {
        diags.push(diag(
            task,
            format!(
                "{}: '{field}' needs {}, but is given {}",
                command_label(task),
                crate::common::with_article(expected.name()),
                crate::common::with_article(actual.actual_name())
            ),
        ));
    }
}

/// The data-bearing argument fields of a command and the type each one accepts. `Unknown`
/// means "either type is fine" (e.g. `list_append.item`, or a match subject which may be a
/// string or a list). Structural fields (`tasks`, `cases`, identifiers, ...) are not listed;
/// they are handled by the control-flow walker, never as data.
fn data_fields(cmd: &str) -> &'static [(&'static str, Ty)] {
    match cmd {
        "print" => &[("text", Ty::Text)],
        "sleep" => &[("seconds", Ty::Str)],
        "unescape" => &[("item", Ty::Unknown)],
        "write" => &[("item", Ty::Unknown), ("path", Ty::Str)],
        "random_choice" => &[("list", Ty::List)],
        "shuffle" => &[("list", Ty::List)],
        "list_join" => &[
            ("list", Ty::List),
            ("before", Ty::Str),
            ("between", Ty::Str),
            ("after", Ty::Str),
        ],
        "text_split" => &[
            ("item", Ty::Str),
            ("between", Ty::Str),
            ("trim_entries", Ty::Str),
            ("discard_empty", Ty::Str),
        ],
        "strip" => &[("text", Ty::Str), ("chars", Ty::Str)],
        "range" => &[("from", Ty::Str), ("to", Ty::Str)],
        "list_concat" => &[("lists", Ty::List)],
        "list_append" => &[("list", Ty::List), ("item", Ty::Unknown)],
        "list_remove" => &[("list", Ty::List), ("item", Ty::Unknown)],
        "list_index" => &[("list", Ty::List), ("index", Ty::Str)],
        "list_slice" => &[
            ("list", Ty::List),
            ("from_index", Ty::Str),
            ("to_index", Ty::Str),
        ],
        "user_input" => &[("prompt", Ty::Text), ("default", Ty::Str)],
        c if c == crate::common::INPUT_CMD => &[("left", Ty::Unknown), ("prompt", Ty::Text)],
        "user_edit" => &[("item", Ty::Str)],
        "user_choice" => &[("list", Ty::List), ("description", Ty::Text)],
        "await_insert" | "await_empty" => &[("name", Ty::Str)],
        "math" => &[("expression", Ty::Str)],
        "speak" => &[
            // Audio blobs can be embedded in the text, which makes it rich text like `print`'s.
            ("text", Ty::Text),
            ("voice_sample_path", Ty::Str),
            ("voice_transcript_path", Ty::Str),
            ("tts_instruction", Ty::Str),
            ("voice_speed", Ty::Str),
        ],
        "shell" => &[
            ("command", Ty::Str),
            ("stdin", Ty::Str),
            ("cwd", Ty::Str),
            ("timeout", Ty::Str),
            ("max_output", Ty::Str),
        ],
        "open" => &[("uri", Ty::Str), ("mime", Ty::Str)],
        "delete" | "delete_except" => &[("wildcards", Ty::List)],
        "chat" => &[
            ("prompt", Ty::Text),
            ("system", Ty::Text),
            ("messages", Ty::List),
            ("enable_tts", Ty::Str),
            ("voice_transcript_path", Ty::Str),
            ("tts_instruction", Ty::Str),
            ("voice_speed", Ty::Str),
        ],
        // The match subject and replace item may be either type; we still embedding-check them.
        "match" => &[("text", Ty::Unknown)],
        "replace" => &[("item", Ty::Unknown)],
        _ => &[],
    }
}

/// Whether a `speak`'s text is a literal with nothing interpolated into it, so it can only be
/// spoken words — never an audio blob, and therefore always in need of a voice to clone.
fn speaks_literal_text(task: &Task) -> bool {
    task.get("text").and_then(Value::as_str).is_some_and(|text| {
        !text.trim().is_empty() && extract_insert_keys(&Value::String(text.to_string())).is_empty()
    })
}

/// The type written to `output_name` by a command, when it is statically determined.
/// `None` means the command produces no tracked output, or one we cannot pin down (the caller
/// then drops the key to `Unknown`).
/// An expression lowered into value position by the parser (see `embedded_expr`): the same task it
/// would be as a statement, carrying `__expr` and no `output_name`.
pub(crate) fn is_embedded_expr(obj: &Map<String, Value>) -> bool {
    obj.get("__expr").and_then(Value::as_bool) == Some(true)
}

/// What an embedded expression evaluates to. `__replace` and `list_index` keep the type of what they
/// operate on (a replace rebuilds its subject, an index yields an element), so they are resolved
/// against the subject rather than by command name.
fn embedded_expr_type(obj: &Map<String, Value>, env: &TypeEnv) -> Ty {
    let cmd = obj.get("cmd").and_then(Value::as_str).unwrap_or("");
    match cmd {
        "replace" => obj
            .get("item")
            .map(|item| value_type(item, env))
            .unwrap_or(Ty::Unknown),
        "list_index" => Ty::Unknown,
        _ => output_type(cmd, obj).unwrap_or(Ty::Unknown),
    }
}

fn output_type(cmd: &str, task: &Task) -> Option<Ty> {
    match cmd {
        "math" | "list_join" | "user_input" | "user_edit" | "strip" => Some(Ty::Str),
        "text_split" | "list_concat" | "list_append" | "list_remove" | "list_slice" | "range" | "shuffle" => {
            Some(Ty::List)
        }
        "shell" | "chat" => Some(object_type(builtin_output_shape(cmd))),
        "open" => Some(open_output_type(task)),
        "unescape" => None, // handled by the caller: output keeps the item's type
        _ => None,
    }
}

fn subtasks(task: &Task) -> Vec<Task> {
    task.get("tasks")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|v| v.as_object().cloned()).collect())
        .unwrap_or_default()
}

fn key_set(task: &Task, field: &str) -> Vec<String> {
    task.get(field)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Every insert key written anywhere in a task subtree — used to "forget" loop-carried keys
/// before analysing a loop body, so a value assigned on one iteration cannot be mistaken for
/// a proven type on the next.
fn collect_writes(tasks: &[Task], out: &mut HashSet<String>) {
    for task in tasks {
        for w in task_write_keys(task) {
            out.insert(w);
        }
        collect_writes(&subtasks(task), out);
        if task.get("cmd").and_then(Value::as_str) == Some("match") {
            if let Some(cases) = task.get("cases").and_then(Value::as_array) {
                for case in cases {
                    if let Some(branch) = case.get("tasks").and_then(Value::as_array) {
                        let branch: Vec<Task> =
                            branch.iter().filter_map(|v| v.as_object().cloned()).collect();
                        collect_writes(&branch, out);
                    }
                }
            }
        }
    }
}

/// Merges the type environments of several control-flow paths. A key survives with a concrete
/// type only if it is present and consistent on *every* merged path; otherwise it is dropped
/// to `Unknown`. `base` is included when a path may bypass all the branches (a non-exhaustive
/// match, a loop that runs zero times, parallel branches that may not have run).
fn merge_envs(branch_ends: &[TypeEnv], base: &TypeEnv, include_base: bool) -> TypeEnv {
    let mut paths: Vec<&TypeEnv> = branch_ends.iter().collect();
    if include_base {
        paths.push(base);
    }
    let Some((first, rest)) = paths.split_first() else {
        return base.clone();
    };
    let mut out = TypeEnv::new();
    for (k, &t0) in first.iter() {
        let mut acc = t0;
        let mut in_all = true;
        for env in rest {
            match env.get(k) {
                Some(&t) => acc = join(acc, t),
                None => {
                    in_all = false;
                    break;
                }
            }
        }
        if in_all && acc != Ty::Unknown {
            out.insert(k.clone(), acc);
        }
    }
    out
}

fn type_check_tasks(tasks: &[Task], env: &mut TypeEnv, diags: &mut Vec<Diagnostic>) {
    // A scope that can jump means a label may be re-entered with a different state, and a
    // forward jump can skip an assignment entirely. Resetting known types at each label keeps
    // the analysis sound across gotos at the cost of some precision inside loops.
    let has_goto = tasks
        .iter()
        .any(|t| t.get("cmd").and_then(Value::as_str) == Some("goto"));
    for task in tasks {
        type_check_task(task, env, has_goto, diags);
    }
}

fn type_check_loop_body(body: &[Task], env: &mut TypeEnv, loop_vars: &[String], diags: &mut Vec<Diagnostic>) {
    let mut writes = HashSet::new();
    collect_writes(body, &mut writes);
    let mut body_env = env.clone();
    for w in &writes {
        body_env.remove(w);
    }
    for v in loop_vars {
        body_env.remove(v);
    }
    type_check_tasks(body, &mut body_env, diags);
    // The body may run zero times, so the pre-loop env is also a valid path.
    *env = merge_envs(&[body_env], env, true);
}

fn type_check_task(task: &Task, env: &mut TypeEnv, has_goto: bool, diags: &mut Vec<Diagnostic>) {
    if is_assign_task(task) {
        if let Some(item) = task.get("item") {
            check_spreads(task, item, env, diags);
            if let Some(name) = task.get("output_name").and_then(Value::as_str) {
                let ty = value_type(item, env);
                set_type(env, name, ty);
            }
        }
        return;
    }

    let Some(cmd) = task.get("cmd").and_then(Value::as_str) else {
        return;
    };

    match cmd {
        "label" => {
            if has_goto {
                env.clear();
            }
            return;
        }
        "goto" => return,
        "proc" => {
            let subs = subtasks(task);
            type_check_tasks(&subs, env, diags);
            return;
        }
        "parallel_wait" | "parallel_race" => {
            let before = env.clone();
            let mut ends = Vec::new();
            for st in subtasks(task) {
                let mut branch = before.clone();
                type_check_task(&st, &mut branch, false, diags);
                ends.push(branch);
            }
            *env = merge_envs(&ends, &before, true);
            return;
        }
        "parallel_one_sided" => {
            // Both branches are checked for their own correctness, but only the racer always
            // completes, so only its end environment carries proven types past the construct.
            let before = env.clone();
            let racer = task.get("racer").and_then(Value::as_i64).unwrap_or(0) as usize;
            let mut racer_end = before.clone();
            for (i, st) in subtasks(task).into_iter().enumerate() {
                let mut branch = before.clone();
                type_check_task(&st, &mut branch, false, diags);
                if i == racer {
                    racer_end = branch;
                }
            }
            *env = merge_envs(&[racer_end], &before, false);
            return;
        }
        "match" => {
            if let Some(text) = task.get("text") {
                check_spreads(task, text, env, diags);
                check_match_patterns(task, text, env, diags);
            }
            check_one_of_lists(task, "cases", env, diags);
            let before = env.clone();
            let mut exhaustive = false;
            let mut ends = Vec::new();
            if let Some(cases) = task.get("cases").and_then(Value::as_array) {
                for case in cases {
                    if let Some(pattern) = case.get("pattern") {
                        if matches!(pattern.as_str(), Some("*" | "+")) {
                            exhaustive = true;
                        }
                        check_spreads(task, pattern, &before, diags);
                    }
                    let branch: Vec<Task> = case
                        .get("tasks")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter_map(|v| v.as_object().cloned()).collect())
                        .unwrap_or_default();
                    let mut branch_env = before.clone();
                    type_check_tasks(&branch, &mut branch_env, diags);
                    ends.push(branch_env);
                }
            }
            *env = merge_envs(&ends, &before, !exhaustive);
            return;
        }
        "declared_proc" => {
            let body = subtasks(task);
            let is_loop = task.get("loop").and_then(Value::as_bool) == Some(true);
            let scoped = task.get("scoped").and_then(Value::as_bool) == Some(true);
            if scoped {
                // Analyse the body in isolation, seeded only with the declared reads, then
                // forget the declared writes in the outer scope (their post-types are not
                // worth threading through the isolation boundary).
                let reads = key_set(task, "read_keys");
                let mut inner: TypeEnv = reads
                    .iter()
                    .filter_map(|k| env.get(k).map(|&t| (k.clone(), t)))
                    .collect();
                if is_loop {
                    type_check_loop_body(&body, &mut inner, &[], diags);
                } else {
                    type_check_tasks(&body, &mut inner, diags);
                }
                for w in key_set(task, "write_keys") {
                    env.remove(&w);
                }
            } else if is_loop {
                type_check_loop_body(&body, env, &[], diags);
            } else {
                type_check_tasks(&body, env, diags);
            }
            return;
        }
        _ => {}
    }

    // Plain command: check its data arguments, then record what it writes.
    for (field, expected) in data_fields(cmd) {
        // A `#( … )`'s source is math, not text: its `{…}` are operands (`check_math_operands`).
        if cmd == "math" && *field == "expression" {
            continue;
        }
        if let Some(v) = task.get(*field) {
            check_spreads(task, v, env, diags);
            check_arg(*expected, v, env, field, task, diags);
        }
    }
    if cmd == "call_function" {
        if let Some(args) = task.get("args") {
            check_spreads(task, args, env, diags);
        }
    }
    // Every element handed to list_concat must itself be a list.
    if cmd == "list_concat" {
        if let Some(lists) = task.get("lists").and_then(Value::as_array) {
            for element in lists {
                if value_type(element, env) == Ty::Str {
                    diags.push(diag(
                        task,
                        "list_concat.lists must contain lists, not strings".to_string(),
                    ));
                }
            }
        }
    }
    if cmd == "replace" {
        check_one_of_lists(task, "maps", env, diags);
    }
    if cmd == "math" {
        check_math_operands(task, env, diags);
    }
    apply_output(task, cmd, env);
}

fn apply_output(task: &Task, cmd: &str, env: &mut TypeEnv) {
    match cmd {
        "delete_except" => {
            // Everything outside the (possibly dynamic) keep-set is gone.
            env.clear();
            return;
        }
        "delete" => {
            forget_deleted(task, env);
            return;
        }
        "call_proc" => {
            for out in key_set(task, "outputs") {
                env.remove(&out);
            }
            return;
        }
        _ => {}
    }

    let Some(name) = task.get("output_name").and_then(Value::as_str) else {
        return;
    };
    let ty = if cmd == "unescape" {
        // unescape keeps the item's type (it just rewrites escaped braces in the leaves).
        task.get("item")
            .map(|item| value_type(item, env))
            .unwrap_or(Ty::Unknown)
    } else {
        output_type(cmd, task).unwrap_or(Ty::Unknown)
    };
    set_type(env, name, ty);
}

/// Drops the keys a `delete` removes. Literal wildcards are matched against the tracked keys;
/// a dynamic (interpolated) wildcard could match anything, so we clear the whole env.
fn forget_deleted(task: &Task, env: &mut TypeEnv) {
    let Some(wildcards) = task.get("wildcards").and_then(Value::as_array) else {
        env.clear();
        return;
    };
    for wildcard in wildcards {
        let Some(pattern) = wildcard.as_str() else {
            env.clear();
            return;
        };
        if pattern.contains('{') || pattern.contains('}') {
            env.clear();
            return;
        }
        let matched: Vec<String> = env
            .keys()
            .filter(|k| wildcard_match(pattern, k))
            .cloned()
            .collect();
        for k in matched {
            env.remove(&k);
        }
    }
}

/// Reports each `?(` case none of whose patterns can match the subject, when the subject is an object
/// of known shape (a literal, a `chat`/`shell` result, or a key holding one).
fn check_match_patterns(task: &Task, subject: &Value, env: &TypeEnv, diags: &mut Vec<Diagnostic>) {
    let Ty::Object(id) = value_type(subject, env) else { return };
    let shape = interned_shape(id);
    let named = match subject {
        Value::String(s) => format!("'{s}'"),
        _ => "the subject".to_string(),
    };
    for case in task.get("cases").and_then(Value::as_array).into_iter().flatten() {
        let Some(pattern) = case.get("pattern") else { continue };
        if pattern_may_match(pattern, &shape, false) {
            continue;
        }
        let hint = if pattern_may_match(pattern, &shape, true) {
            "; add '**' to the pattern to match an object with more keys"
        } else {
            ""
        };
        diags.push(diag(
            task,
            format!(
                "the pattern {} never matches {named}, which is {}{hint}",
                crate::common::pattern_source(pattern),
                shape.describe()
            ),
        ));
    }
}

/// A `#( … )`'s operands against what the keys they read are known to hold: a number position needs a
/// string, a list position a list.
fn check_math_operands(task: &Task, env: &TypeEnv, diags: &mut Vec<Diagnostic>) {
    use crate::math::{Operand, Role};
    let Some(source) = task.get("expression").and_then(Value::as_str) else { return };
    let Ok(expr) = crate::math::parse_expression(source) else { return };
    for (operand, role) in crate::math::operands(&expr) {
        let (shown, ty) = match &operand {
            Operand::Interp(raw) => match get_simple_insertkey(raw) {
                Some(key) => (raw.clone(), type_of_key(&key, env)),
                None => continue,
            },
            // A bare name only ever names a list.
            Operand::Name(name) => {
                let ty = type_of_key(name, env);
                if matches!(ty, Ty::Str | Ty::Text | Ty::Blob | Ty::Object(_)) {
                    diags.push(diag(
                        task,
                        format!(
                            "#({source}): '{name}' holds {}, but a bare name must be a list; \
                             interpolate a number as '{{{name}}}'",
                            crate::common::with_article(ty.actual_name())
                        ),
                    ));
                }
                continue;
            }
        };
        let wrong = match (role, ty) {
            (Role::Number, Ty::List | Ty::Object(_) | Ty::Text | Ty::Blob) => Some("a number"),
            (Role::List, Ty::Str | Ty::Text | Ty::Blob | Ty::Object(_)) => Some("a list"),
            (Role::ListOrNumber, Ty::Object(_) | Ty::Text | Ty::Blob) => Some("a list or a number"),
            _ => None,
        };
        if let Some(needs) = wrong {
            diags.push(diag(
                task,
                format!(
                    "#({source}): '{shown}' holds {}, but needs {needs} there",
                    crate::common::with_article(ty.actual_name())
                ),
            ));
        }
    }
}

/// Each `|{list}` in the patterns of `task[field]` (match cases or rule maps) must spread a list.
fn check_one_of_lists(task: &Task, field: &str, env: &TypeEnv, diags: &mut Vec<Diagnostic>) {
    fn walk(task: &Task, pattern: &Value, env: &TypeEnv, diags: &mut Vec<Diagnostic>) {
        match pattern {
            Value::Object(obj) => {
                if let Some(list) = obj.get(crate::common::PATTERN_OR).filter(|l| !l.is_array()) {
                    let ty = value_type(list, env);
                    if !matches!(ty, Ty::List | Ty::Unknown) {
                        diags.push(diag(
                            task,
                            format!(
                                "'|{}' spreads a list into alternatives, but it is {}",
                                crate::common::pattern_source(list),
                                crate::common::with_article(ty.actual_name())
                            ),
                        ));
                    }
                }
                obj.values().for_each(|v| walk(task, v, env, diags));
            }
            Value::Array(items) => items.iter().for_each(|v| walk(task, v, env, diags)),
            _ => {}
        }
    }
    for entry in task.get(field).and_then(Value::as_array).into_iter().flatten() {
        if let Some(pattern) = entry.get("pattern") {
            walk(task, pattern, env, diags);
        }
    }
}

/// Whether `pattern` might match a value of `shape`. `false` only when it provably cannot: a known
/// object, list or string meeting an object or list pattern it cannot fit. Text patterns, `*` and
/// `~` are never ruled out. `as_if_rest` reads every object pattern as ending in `**`, which tells
/// whether a `**` is all a pattern lacks.
fn pattern_may_match(pattern: &Value, shape: &Shape, as_if_rest: bool) -> bool {
    use crate::common::PatternNode;
    let rest = crate::common::OBJECT_PATTERN_REST;
    match crate::common::pattern_node(pattern) {
        PatternNode::Or(Value::Array(terms)) => return terms.iter().any(|t| pattern_may_match(t, shape, as_if_rest)),
        PatternNode::And(terms) => return terms.iter().all(|t| pattern_may_match(t, shape, as_if_rest)),
        PatternNode::Or(_) | PatternNode::Not(_) => return true,
        PatternNode::Leaf => {}
    }
    let spreads = |p: &Value| match p {
        Value::Array(items) => items.iter().any(|i| i.get(crate::common::SPREAD).is_some()),
        Value::Object(map) => map.keys().any(|k| k.starts_with(crate::common::SPREAD)),
        _ => false,
    };
    match (pattern, shape) {
        (_, Shape::Unknown) => true,
        // What a `{x}...` contributes is known only at run time.
        (Value::Array(_) | Value::Object(_), Shape::List(_) | Shape::Object(_)) if spreads(pattern) => true,
        (Value::Object(pats), Shape::Object(fields)) if !is_embedded_expr(pats) => {
            let named: Vec<(&String, &Value)> = pats.iter().filter(|(k, _)| *k != rest).collect();
            if !as_if_rest && !pats.contains_key(rest) && named.len() != fields.len() {
                return false;
            }
            named.iter().all(|(key, sub)| {
                crate::runtime::is_wildcard_key(key)
                    || fields
                        .iter()
                        .find(|(k, _)| k == *key)
                        .is_some_and(|(_, field)| pattern_may_match(sub, field, as_if_rest))
            })
        }
        (Value::Object(pats), _) if !is_embedded_expr(pats) => false,
        (Value::Array(_), Shape::Object(_) | Shape::Scalar) => false,
        (Value::Array(pats), Shape::List(elems)) => {
            let spans = pats.iter().filter(|p| matches!(p.as_str(), Some("**" | "++"))).count();
            let fixed = pats.len() - spans;
            if spans > 0 { elems.len() >= fixed } else { elems.len() == fixed }
        }
        _ => true,
    }
}

/// Strong update: a known type overwrites; `Unknown` removes the key so it reads as `Unknown`
/// rather than a stale concrete type.
fn set_type(env: &mut TypeEnv, key: &str, ty: Ty) {
    if is_dynamic_or_special_key(key) {
        return;
    }
    if ty == Ty::Unknown {
        env.remove(key);
    } else {
        env.insert(key.to_string(), ty);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn analyze_source(source: &str) -> Result<()> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "interpolation-engine-analyzer-test-{}-{nonce}.ie",
            std::process::id(),
        ));
        fs::write(&path, source)?;
        let mut ctx = ProgramLoadContext::new(path.clone(), None)?;
        let program = crate::parser::load_program(&mut ctx)?;
        let result = analyze_program(&program, &ctx);
        let _ = fs::remove_file(path);
        result
    }

    #[test]
    fn one_sided_race_racer_write_is_defined_afterward() {
        // `|&` always runs the racer (left) to completion, so its write is known after the block.
        analyze_source(
            r#"
            { r = yes } |& { w = yes }
            done = "{r}"
            save_states()
            "#,
        )
        .expect("the racer's write should be defined after a one-sided race");
    }

    #[test]
    fn one_sided_race_waiter_write_is_not_guaranteed() {
        // The waiter (right of `|&`) may be cancelled when the racer wins, so its write is not
        // guaranteed afterward and reading it must be flagged.
        let err = analyze_source(
            r#"
            { r = yes } |& { w = yes }
            done = "{w}"
            save_states()
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("never assigned"), "{err}");
    }

    #[test]
    fn destructuring_shell_object_partial_pattern_is_accepted() {
        analyze_source(
            r#"
            ( stdout = out, exit_code = code ++ ) = shell(command = "ls")
            done = "{out}{code}"
            save_states()
            "#,
        )
        .expect("partial object destructuring of shell should pass");
        let err = analyze_source(
            r#"
            ( stdout = out, exit_code = code ) = shell(command = "ls")
            done = "{out}{code}"
            save_states()
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("add `++`"), "{err}");
    }

    #[test]
    fn chat_returns_content_and_extracted_output_separately() {
        analyze_source(
            r#"
            ( content = full, output = picked ++ ) = chat(prompt = "hi", start_str = "<a>", stop_str = "</a>")
            done = "{full}{picked}"
            save_states()
            "#,
        )
        .expect("content and output are both keys of the chat envelope");

        let err = analyze_source(
            r#"
            ( text = x ++ ) = chat(prompt = "hi")
            done = "{x}"
            save_states()
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("text"), "{err}");
    }

    #[test]
    fn destructuring_unknown_shell_key_is_rejected_at_analysis() {
        let err = analyze_source(
            r#"
            ( missing = x ) = shell(command = "ls")
            done = "{x}"
            save_states()
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
    }

    #[test]
    fn destructuring_list_pattern_on_object_is_rejected() {
        let err = analyze_source(
            r#"
            [ a, b ] = shell(command = "ls")
            done = "{a}{b}"
            save_states()
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("expects a list"), "{err}");
    }

    #[test]
    fn destructuring_inferred_function_list_arity_mismatch_is_rejected() {
        let err = analyze_source(
            r#"
            define f(x) atom{ return([ a, b ]) }
            [ p, q, r ] = f(x = hi)
            done = "{p}"
            save_states()
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("list of 3"), "{err}");
    }

    #[test]
    fn destructuring_inferred_function_object_pattern_passes() {
        analyze_source(
            r#"
            define mk(x) atom{ return(( name = a, role = b )) }
            ( role = who ++ ) = mk(x = hi)
            done = "{who}"
            save_states()
            "#,
        )
        .expect("partial object pattern matching the inferred function shape should pass");
    }

    #[test]
    fn destructuring_function_with_unprovable_shape_defers_to_runtime() {
        // A function whose return value is an interpolation has no static shape, so destructuring it
        // any way must NOT raise a (false) analysis error.
        analyze_source(
            r#"
            define g(x) atom{ return("{x}") }
            [ a, b ] = g(x = hi)
            done = "{a}"
            save_states()
            "#,
        )
        .expect("an unprovable function shape must not produce a false positive");
    }

    #[test]
    fn bare_proc_inside_scoped_proc_shares_validation_scope() {
        analyze_source(
            r#"
            out = f(input) {
                scratch = "{input}"
                {
                    scratch = "{scratch}!"
                    out = "{scratch}"
                }
            }
            input = hi
            out = f(input)
            save_states()
            "#,
        )
        .expect("bare proc should share scoped validation context");
    }

    #[test]
    fn local_read_then_write_is_not_treated_as_read_only_input() {
        analyze_source(
            r#"
            out = f(input) {
                scratch = "{input}"
                scratch = unescape(item = "{scratch}")
                out = "{scratch}"
            }
            input = hi
            out = f(input)
            save_states()
            "#,
        )
        .expect("local scratch can be read and reassigned");
    }

    #[test]
    fn list_or_element_embedded_in_text_is_accepted() {
        analyze_source(
            r#"
            xs = [a, b, c]
            print(text = "items: {xs}, first: {xs[1]}, last: {xs[-1]}")
            save_states()
            "#,
        )
        .expect("a list in text is written as its source");
    }

    #[test]
    fn image_blob_embedded_in_text_makes_rich_text() {
        // Embedding a blob in ordinary text is allowed: `cap` becomes rich text (a string carrying
        // the image), which a display/chat command can later consume.
        analyze_source(
            r#"
            img = open(uri = "bar.png")
            cap = "caption {img}"
            print(text = "{cap}")
            save_states()
            "#,
        )
        .expect("a blob embedded in text produces rich text, usable by a display command");
    }

    #[test]
    fn a_capture_must_be_bound_whenever_its_pattern_matches() {
        for source in ["x = a\n{x} ?(* | b) y = {1}", "x = a\n{x} ?(!*) y = 1", "x = a\n{x} ?([*] | +) y = 1"] {
            let err = analyze_source(source).expect_err(source).to_string();
            assert!(err.contains("captures inside"), "{source}: {err}");
        }
        analyze_source("x = a\n{x} ?(* & !b & (+ | c)) y = {1}").expect("captures joined by &");
    }

    #[test]
    fn an_escape_that_means_nothing_is_a_load_error() {
        let err = analyze_source("x = 'a\\d'").expect_err("\\d").to_string();
        assert!(err.contains("is not an escape"), "{err}");
        analyze_source("x = 'a\\\\d \\n \\{'").expect("meaningful escapes");
    }

    #[test]
    fn rich_text_in_a_pure_text_field_is_rejected() {
        // ...but that rich text has no plain-string form, so a pure-text field rejects it.
        let err = analyze_source(
            r#"
            img = open(uri = "bar.png")
            cap = "caption {img}"
            n = #({cap})
            save_states()
            "#,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("holds a string with an embedded blob, but needs a number there"),
            "{err}"
        );
    }

    #[test]
    fn image_blob_embedded_in_display_command_is_allowed() {
        // print/user_input/user_choice/chat accept an embedded image; it desugars to image parts.
        analyze_source(
            r#"
            img = open(uri = "bar.png")
            print(text = "caption {img}")
            chosen = user_input(prompt = "look {img}")
            save_states()
            "#,
        )
        .expect("display commands accept an embedded image blob");
    }

    #[test]
    fn generation_args_can_supply_chat_message_fields() {
        // A prompt/system/messages set globally satisfies chat's "needs messages or prompt".
        analyze_source(
            r#"
            generation_args(model = m, prompt = "hello")
            answer = chat()
            save_states()
            "#,
        )
        .expect("a bare chat() is valid when generation_args supplies the prompt");

        analyze_source(
            r#"
            generation_args(model = m, system = "You are terse.")
            answer = chat(prompt = "hi")
            save_states()
            "#,
        )
        .expect("a global system prompt coexists with a per-call prompt");
    }

    #[test]
    fn chat_still_needs_a_prompt_from_somewhere() {
        let err = analyze_source(
            r#"
            generation_args(model = m, temperature = "1")
            answer = chat()
            save_states()
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("requires either"), "{err}");
    }

    #[test]
    fn text_open_interpolates_into_string_fine() {
        // open() of a text file yields a string, which embeds in text like any other string.
        analyze_source(
            r#"
            notes = open(uri = "foo.md")
            print(text = "notes: {notes}")
            save_states()
            "#,
        )
        .expect("a text file opened with open() is a string and embeds fine");
    }

    #[test]
    fn whole_list_into_string_arg_is_rejected() {
        let err = analyze_source(
            r#"
            xs = [a, b, c]
            print(text = "{xs}")
            save_states()
            "#,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("needs a string, but is given a list"),
            "{err}"
        );
    }

    #[test]
    fn string_into_list_arg_is_rejected() {
        let err = analyze_source(
            r#"
            s = hello
            out = list_append(list = "{s}", item = x)
            save_states()
            "#,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("needs a list, but is given a string"),
            "{err}"
        );
    }

    #[test]
    fn list_producer_output_type_is_tracked() {
        // text_split yields a list; spreading it into an object must be caught downstream.
        let err = analyze_source(
            r#"
            parts = text_split(item = "a,b,c", between = ",")
            o = ({parts}...)
            save_states()
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("spreads an object into an object, but it is a list"), "{err}");
    }

    #[test]
    fn whole_list_into_list_arg_is_fine() {
        analyze_source(
            r#"
            xs = [a, b]
            ys = list_append(list = "{xs}", item = c)
            save_states()
            "#,
        )
        .expect("passing a list value to a list argument is fine");
    }

    #[test]
    fn match_branch_type_disagreement_is_not_flagged() {
        // x is a list on one branch and a string on the catch-all, so its type after the match
        // is unprovable -> embedding it must NOT be flagged.
        analyze_source(
            r#"
            x = hi
            {x} ?(
                "foo": { x = [1, 2] }
                "*": { }
            )
            print(text = "value: {x}")
            save_states()
            "#,
        )
        .expect("an unprovable post-branch type must not be flagged");
    }

    #[test]
    fn types_are_forgotten_at_labels_in_goto_scopes() {
        // A forward jump could skip the list assignment, so the analyzer must not assume x is
        // still a list once the label can be re-entered.
        analyze_source(
            r#"
            x = [1, 2]
            label(loop)
            print(text = "value: {x}")
            goto(loop)
            save_states()
            "#,
        )
        .expect("known types are dropped at labels when the scope contains a goto");
    }

    #[test]
    fn unknown_typed_value_is_not_flagged() {
        // A function result has unknown type, so embedding it is allowed.
        analyze_source(
            r#"
            greet = f(name) {
                greet = "hello {name}"
            }
            name = world
            greet = f(name)
            print(text = "{greet}")
            save_states()
            "#,
        )
        .expect("unknown-typed values must not be flagged");
    }

    #[test]
    fn repository_example_programs_validate() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .to_path_buf();
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(root.join("examples")).expect("examples dir") {
            let path = entry.expect("entry").path();
            if path.extension().and_then(|s| s.to_str()) == Some("ie") {
                // Files that are not expected to validate: new_syntax.ie documents the syntax,
                // any `old_*.ie` preserves the original (older-syntax) semantics a current example
                // was ported from (e.g. old_text_adventure.ie -> text_adventure.ie), and any
                // `fail*.ie` is a deliberate validation-failure repro (the real fail fixtures live
                // under implementation/tests/validator/fail).
                let name = path.file_name().and_then(|s| s.to_str());
                if name == Some("new_syntax.ie")
                    || name.is_some_and(|n| n.starts_with("old_") || n.starts_with("fail"))
                {
                    continue;
                }
                paths.push(path);
            }
        }
        for entry in std::fs::read_dir(root.join("implementation/tests/terminal_capture/programs"))
            .expect("terminal capture programs dir")
        {
            let path = entry.expect("entry").path();
            if path.extension().and_then(|s| s.to_str()) == Some("ie") {
                paths.push(path);
            }
        }

        paths.sort();
        for path in paths {
            let mut ctx = ProgramLoadContext::new(path.clone(), None).expect("load ctx");
            let program = crate::parser::load_program(&mut ctx)
                .unwrap_or_else(|err| panic!("{} failed to parse: {err}", path.display()));
            analyze_program(&program, &ctx)
                .unwrap_or_else(|err| panic!("{} failed validation: {err}", path.display()));
        }
    }

    // ---- validator behaviour, exercised end to end against real .ie programs ----------------
    //
    // The cases live as actual programs under tests/validator/{pass,fail}. Each `fail` program
    // must be rejected by the validator; each `pass` program must be accepted. Add a case by
    // dropping a .ie file in the right directory — no Rust changes needed.

    fn validator_dir(kind: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/validator")
            .join(kind)
    }

    fn ie_files(dir: &PathBuf) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let path = entry.expect("entry").path();
            if path.extension().and_then(|s| s.to_str()) == Some("ie") {
                paths.push(path);
            }
        }
        paths.sort();
        assert!(!paths.is_empty(), "no .ie fixtures in {}", dir.display());
        paths
    }

    /// Parses a fixture (which must parse cleanly) and runs the validator, returning its verdict.
    fn validate_file(path: &PathBuf) -> Result<()> {
        let mut ctx = ProgramLoadContext::new(path.clone(), None).expect("load ctx");
        let program = crate::parser::load_program(&mut ctx)
            .unwrap_or_else(|err| panic!("{} should parse but failed: {err}", path.display()));
        analyze_program(&program, &ctx)
    }

    #[test]
    fn valid_programs_pass_the_validator() {
        for path in ie_files(&validator_dir("pass")) {
            validate_file(&path)
                .unwrap_or_else(|err| panic!("{} should validate but failed: {err}", path.display()));
        }
    }

    #[test]
    fn invalid_programs_are_rejected_by_the_validator() {
        // Each fixture parses fine; the validator (not the parser) must reject it.
        for path in ie_files(&validator_dir("fail")) {
            if validate_file(&path).is_ok() {
                panic!("{} should have failed validation but passed", path.display());
            }
        }
    }

    #[test]
    fn malformed_programs_are_rejected_by_the_parser() {
        // These never reach the validator: the parser itself must reject them — promptly, not by
        // looping forever (e.g. on a stray closer with no matching opener). A regression here
        // would hang the test rather than fail it, so a per-fixture timeout is also reasonable.
        for path in ie_files(&validator_dir("parse_fail")) {
            let mut ctx = ProgramLoadContext::new(path.clone(), None).expect("load ctx");
            if crate::parser::load_program(&mut ctx).is_ok() {
                panic!("{} should have failed to parse but parsed", path.display());
            }
        }
    }

    // The {ARGn} check depends on how many arguments are actually passed, so it runs at start-up
    // rather than in static analysis. Drive it against a real program both ways.
    #[test]
    fn program_argument_count_is_enforced_at_startup() {
        let path = validator_dir("arg").join("needs_one_arg.ie");
        let mut ctx = ProgramLoadContext::new(path.clone(), None).expect("load ctx");
        let program = crate::parser::load_program(&mut ctx).expect("parse");
        // Static analysis accepts it (ARGs look fine until we know the count) ...
        analyze_program(&program, &ctx).expect("ARG references pass static analysis");
        // ... and the count is enforced when the program starts.
        check_program_arguments(&program, 0).expect_err("{ARG1} with no arguments must fail");
        check_program_arguments(&program, 1).expect("{ARG1} with one argument is fine");
    }



}
