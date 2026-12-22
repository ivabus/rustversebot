//! Stateful Jupyter-like Rhai notebook over immutable source views and tool call history.
mod history;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, bail, ensure};
use history::{JsonView, ReadResult};
use rhai::{AST, Array, Dynamic, Engine, EvalAltResult, ImmutableString, Map, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    source: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Calculation {
    script: String,
    #[serde(default)]
    bindings: Vec<Binding>,
}

const MAX_VALUES: usize = 512;
const MAX_RESULT_NODES: usize = 512;
const MAX_RESULT_DEPTH: usize = 8;
const MAX_RESULT_BYTES: usize = 16_384;
const MAX_STDOUT_LINES: usize = 32;
const MAX_STDOUT_BYTES: usize = 4096;
const SYSTEM_VARS: [&str; 3] = ["calls", "out", "last"];

pub(crate) struct Prepared {
    request: Calculation,
    values: Vec<(String, bool, Numbers)>,
}

enum Numbers {
    Scalar(f64),
    Array(Vec<f64>),
    Matches(Vec<NumericMatch>),
}

#[derive(Serialize)]
struct NumericMatch {
    path: String,
    value: f64,
}

fn number(value: &Value) -> Result<f64> {
    const EXACT_INTEGER_LIMIT: u64 = 1 << 53;
    if let Some(abs) = value
        .as_u64()
        .or_else(|| value.as_i64().map(i64::unsigned_abs))
    {
        ensure!(
            abs <= EXACT_INTEGER_LIMIT,
            "Integer exceeds exact floating-point input range"
        );
    }
    value.as_f64().context("Expected a numeric field")
}

fn expand_wildcard(
    entry: &Value,
    pointer_path: &str,
    remaining: usize,
) -> Result<Vec<NumericMatch>> {
    let mut nodes = vec![(String::new(), entry)];
    for segment in pointer_path[1..].split('/') {
        let pointer = format!("/{segment}");
        let mut next = Vec::new();
        for (path, node) in nodes {
            if segment != "*" {
                let path = format!("{path}{pointer}");
                let child = node
                    .pointer(&pointer)
                    .with_context(|| format!("Missing field at {path}"))?;
                next.push((path, child));
                continue;
            }
            match node {
                Value::Array(items) => {
                    ensure!(
                        items.len() <= MAX_VALUES - next.len(),
                        "Too many wildcard matches at {path}"
                    );
                    next.extend(
                        items
                            .iter()
                            .enumerate()
                            .map(|(i, v)| (format!("{path}/{i}"), v)),
                    );
                }
                Value::Object(fields) => {
                    ensure!(
                        fields.len() <= MAX_VALUES - next.len(),
                        "Too many wildcard matches at {path}"
                    );
                    next.extend(fields.iter().map(|(key, v)| {
                        let key = key.replace('~', "~0").replace('/', "~1");
                        (format!("{path}/{key}"), v)
                    }));
                }
                _ => bail!("Wildcard expects an array or object at {path}"),
            }
        }
        nodes = next;
    }
    ensure!(nodes.len() <= remaining, "Too many numeric inputs");
    nodes
        .into_iter()
        .map(|(path, node)| {
            let value = number(node).with_context(|| format!("At {path}"))?;
            Ok(NumericMatch { path, value })
        })
        .collect()
}

impl Binding {
    fn resolve(&self, sources: &HashMap<String, Value>, count: &mut usize) -> Result<Numbers> {
        let entry = sources
            .get(&self.source)
            .context("Unknown source in this run")?;
        validate_pointer(&self.path)?;
        resolve_numbers(entry, &self.path, count)
    }
}

fn validate_pointer(path: &str) -> Result<()> {
    ensure!(path.starts_with('/'), "JSON pointer must start with /");
    ensure!(
        path.len() <= 384,
        "JSON pointer is {} bytes; maximum is 384",
        path.len()
    );
    Ok(())
}

fn resolve_numbers(entry: &Value, path: &str, count: &mut usize) -> Result<Numbers> {
    let value = if path.split('/').any(|s| s == "*") {
        let matches = expand_wildcard(entry, path, MAX_VALUES - *count)?;
        *count += matches.len();
        Numbers::Matches(matches)
    } else {
        let v = entry.pointer(path).context("Missing numeric input")?;
        if let Some(items) = v.as_array() {
            *count += items.len();
            ensure!(*count <= MAX_VALUES, "Too many numeric inputs");
            Numbers::Array(items.iter().map(number).collect::<Result<Vec<_>>>()?)
        } else {
            *count += 1;
            ensure!(*count <= MAX_VALUES, "Too many numeric inputs");
            Numbers::Scalar(number(v)?)
        }
    };
    Ok(value)
}

impl Calculation {
    pub fn prepare(self, sources: &HashMap<String, Value>) -> Result<Prepared> {
        ensure!(
            self.bindings.len() <= 12,
            "Received {} bindings; maximum is 12. Split the calculation or bind a numeric array",
            self.bindings.len()
        );
        ensure!(
            self.script.len() <= 2048,
            "Script is {} bytes; maximum is 2048. Shorten it or split the calculation",
            self.script.len()
        );
        let mut count = 0;
        let mut values = Vec::with_capacity(self.bindings.len());
        for (i, binding) in self.bindings.iter().enumerate() {
            let explicit_name = binding.name.is_some();
            let name = binding.name.clone().unwrap_or_else(|| format!("x{i}"));
            // Rhai applies the same identifier and reserved-word rules to function pointers.
            ensure!(
                name.len() <= 64
                    && !SYSTEM_VARS.contains(&name.as_str())
                    && rhai::FnPtr::new(name.as_str()).is_ok(),
                "Invalid variable name for bindings[{i}]: {name}"
            );
            ensure!(
                !values.iter().any(|(existing, _, _)| existing == &name),
                "Duplicate variable name for bindings[{i}]: {name}"
            );
            let value = binding.resolve(sources, &mut count).map_err(|err| {
                anyhow::anyhow!(
                    "bindings[{i}] {name} ({} at {}): {err:#}",
                    binding.source,
                    binding.path
                )
            })?;
            values.push((name, explicit_name, value));
        }
        Ok(Prepared {
            request: self,
            values,
        })
    }
}

#[derive(Default)]
struct StdoutBuffer {
    lines: Vec<String>,
    bytes: usize,
    truncated: bool,
}

impl StdoutBuffer {
    fn push(&mut self, text: &str) {
        if self.truncated {
            return;
        }
        if self.lines.len() >= MAX_STDOUT_LINES || self.bytes >= MAX_STDOUT_BYTES {
            self.lines.push("…".into());
            self.truncated = true;
            return;
        }
        let allowance = MAX_STDOUT_BYTES - self.bytes;
        if text.len() <= allowance {
            self.bytes += text.len();
            self.lines.push(text.to_owned());
        } else {
            let end = text.floor_char_boundary(allowance);
            self.bytes = MAX_STDOUT_BYTES;
            self.lines.push(format!("{}…", &text[..end]));
            self.truncated = true;
        }
    }
}

struct NotebookJob {
    new_sources: Vec<(String, Arc<Value>)>,
    prepared: Prepared,
    calls: Vec<Arc<Value>>,
    reply: tokio::sync::oneshot::Sender<Result<Value>>,
}

/// Async `Send + Sync` handle to a lazily spawned single-threaded Rhai [`Notebook`].
#[derive(Default)]
pub(crate) struct NotebookSession {
    synced_sources: HashSet<String>,
    tx: Option<tokio::sync::mpsc::UnboundedSender<NotebookJob>>,
}

impl NotebookSession {
    pub fn enqueue(
        &mut self,
        sources: &HashMap<String, Value>,
        prepared: Prepared,
        calls: Vec<Arc<Value>>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<Value>>> {
        if self.tx.as_ref().is_none_or(|tx| tx.is_closed()) {
            self.synced_sources.clear();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<NotebookJob>();
            std::thread::Builder::new()
                .name("rhai-notebook".into())
                .spawn(move || {
                    let mut notebook = Notebook::default();
                    while let Some(job) = rx.blocking_recv() {
                        for (key, value) in job.new_sources {
                            notebook.sources.insert(key, value);
                        }
                        let output = notebook.run(job.prepared, job.calls);
                        let _ = job.reply.send(output);
                    }
                })
                .context("Failed to spawn Rhai notebook worker")?;
            self.tx = Some(tx);
        }
        let mut new_sources = Vec::new();
        for (key, value) in sources {
            if self.synced_sources.insert(key.clone()) {
                new_sources.push((key.clone(), Arc::new(value.clone())));
            }
        }
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx
            .as_ref()
            .expect("notebook channel initialized")
            .send(NotebookJob {
                new_sources,
                prepared,
                calls,
                reply: reply_tx,
            })
            .map_err(|_| anyhow::anyhow!("Rhai notebook worker stopped unexpectedly"))?;
        Ok(reply_rx)
    }
}

/// Persistent Jupyter-like Rhai session for a single research or diff run.
#[derive(Default)]
struct Notebook {
    scope: Scope<'static>,
    functions: AST,
    outputs: Vec<Dynamic>,
    sources: HashMap<String, Arc<Value>>,
}

impl Notebook {
    #[cfg(test)]
    fn sync_sources(&mut self, latest: &HashMap<String, Value>) {
        for (key, value) in latest {
            if !self.sources.contains_key(key) {
                self.sources.insert(key.clone(), Arc::new(value.clone()));
            }
        }
    }

    pub fn run(&mut self, prepared: Prepared, calls: Vec<Arc<Value>>) -> Result<Value> {
        let stdout = Arc::new(Mutex::new(StdoutBuffer::default()));
        let dynamic_inputs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let reset_requested = Arc::new(Mutex::new(false));

        let saved_var_names: Arc<Vec<String>> = Arc::new({
            let mut names: Vec<String> = self
                .scope
                .iter_raw()
                .map(|(name, _, _)| name.to_owned())
                .filter(|name| !SYSTEM_VARS.contains(&name.as_str()))
                .collect();
            names.sort();
            names.dedup();
            names
        });

        let engine = build_engine(
            &self.sources,
            Arc::clone(&stdout),
            Arc::clone(&dynamic_inputs),
            saved_var_names,
            Arc::clone(&reset_requested),
        );

        let mut working_scope = self.scope.clone();
        history::bind_calls(&mut working_scope, calls);
        working_scope.push_constant("out", self.outputs.clone());
        working_scope.push_constant(
            "last",
            self.outputs.last().cloned().unwrap_or(Dynamic::UNIT),
        );

        let mut inputs = Vec::with_capacity(prepared.values.len());
        let mut positional_names = Vec::new();
        for ((name, explicit_name, value), binding) in
            prepared.values.into_iter().zip(prepared.request.bindings)
        {
            let mut reference = json!(binding);
            let input = numbers_to_dynamic(value, &mut reference);
            if explicit_name {
                working_scope.set_or_push(name, input);
            } else {
                positional_names.push(name.clone());
                working_scope.push_constant(name, input);
            }
            inputs.push(reference);
        }

        let cell_ast = engine
            .compile_with_scope(&working_scope, &prepared.request.script)
            .map_err(|error| anyhow::anyhow!("Calculation: {error}"))?;
        let mut run_ast = self.functions.merge(&cell_ast);
        let raw_result = engine
            .eval_ast_with_scope::<Dynamic>(&mut working_scope, &run_ast)
            .map_err(|error| anyhow::anyhow!("Calculation: {error}"))?;

        let mut node_budget = MAX_RESULT_NODES;
        let json_result = dynamic_to_json(&raw_result, 0, &mut node_budget)?;
        ensure!(
            serde_json::to_vec(&json_result)?.len() <= MAX_RESULT_BYTES,
            "Calculation result exceeds {MAX_RESULT_BYTES} bytes; summarize or slice the output"
        );

        // Commit state only after the cell completes and produces a valid serializable output.
        for sys in SYSTEM_VARS {
            let _ = working_scope.remove::<()>(sys);
        }
        for temp in positional_names {
            let _ = working_scope.remove::<()>(&temp);
        }
        if *reset_requested.lock().unwrap() {
            self.scope.clear();
            self.functions = AST::empty();
            self.outputs.clear();
        } else {
            run_ast.clear_statements();
            self.functions = run_ast;
            self.scope = working_scope;
            self.outputs
                .push(stored_cell_output(&raw_result, &json_result));
        }

        inputs.extend(std::mem::take(&mut *dynamic_inputs.lock().unwrap()));
        let mut payload = json!({
            "result": json_result,
            "inputs": inputs,
        });
        let lines = std::mem::take(&mut stdout.lock().unwrap().lines);
        if !lines.is_empty() {
            payload["stdout"] = json!(lines);
        }
        Ok(payload)
    }
}

impl Prepared {
    #[cfg(test)]
    pub fn run(self, calls: Vec<Arc<Value>>) -> Result<Value> {
        Notebook::default().run(self, calls)
    }
}

fn numbers_to_dynamic(value: Numbers, reference: &mut Value) -> Dynamic {
    match value {
        Numbers::Array(array) => {
            Dynamic::from_array(array.into_iter().map(Dynamic::from_float).collect())
        }
        Numbers::Scalar(n) => Dynamic::from_float(n),
        Numbers::Matches(matches) => {
            reference["matches"] = json!(matches);
            Dynamic::from_array(
                matches
                    .into_iter()
                    .map(|m| Dynamic::from_float(m.value))
                    .collect(),
            )
        }
    }
}

fn stored_cell_output(raw: &Dynamic, serialized: &Value) -> Dynamic {
    if raw.is::<JsonView>() {
        json_to_dynamic(serialized)
    } else {
        raw.clone()
    }
}

fn json_to_dynamic(value: &Value) -> Dynamic {
    match value {
        Value::Null => Dynamic::UNIT,
        Value::Bool(b) => (*b).into(),
        Value::Number(n) => n
            .as_i64()
            .map(Dynamic::from_int)
            .or_else(|| n.as_f64().map(Dynamic::from_float))
            .unwrap_or(Dynamic::UNIT),
        Value::String(s) => s.as_str().into(),
        Value::Array(items) => Dynamic::from_array(items.iter().map(json_to_dynamic).collect()),
        Value::Object(fields) => {
            let map: Map = fields
                .iter()
                .map(|(k, v)| (k.as_str().into(), json_to_dynamic(v)))
                .collect();
            Dynamic::from_map(map)
        }
    }
}

fn build_engine(
    sources: &HashMap<String, Arc<Value>>,
    stdout: Arc<Mutex<StdoutBuffer>>,
    dynamic_inputs: Arc<Mutex<Vec<Value>>>,
    saved_var_names: Arc<Vec<String>>,
    reset_requested: Arc<Mutex<bool>>,
) -> Engine {
    let mut engine = Engine::new();
    engine
        .set_max_operations(32_000)
        .set_max_variables(96)
        .set_max_expr_depths(32, 32)
        .set_max_call_levels(16)
        .set_max_array_size(MAX_VALUES)
        .set_max_string_size(2048)
        .set_max_map_size(64);
    engine.disable_symbol("eval");

    let print_buf = Arc::clone(&stdout);
    engine.on_print(move |text| {
        print_buf.lock().unwrap().push(text);
    });
    let debug_buf = stdout;
    engine.on_debug(move |text, source, pos| {
        let line = match (source, pos.line()) {
            (Some(src), Some(line)) => format!("[{src}:{line}] {text}"),
            (None, Some(line)) => format!("[line {line}] {text}"),
            _ => text.to_owned(),
        };
        debug_buf.lock().unwrap().push(&line);
    });

    history::register(&mut engine);

    engine.register_fn(
        "to_array",
        |range: std::ops::Range<i64>| -> Result<Array, Box<EvalAltResult>> {
            let count =
                usize::try_from(range.end.saturating_sub(range.start)).unwrap_or(usize::MAX);
            if count > MAX_VALUES {
                return Err(format!("Range exceeds maximum array size ({MAX_VALUES})").into());
            }
            Ok(range.map(Dynamic::from_int).collect())
        },
    );
    engine.register_fn(
        "to_array",
        |range: std::ops::RangeInclusive<i64>| -> Result<Array, Box<EvalAltResult>> {
            let count = if range.end() < range.start() {
                0
            } else {
                usize::try_from(range.end().saturating_sub(*range.start()))
                    .ok()
                    .and_then(|d| d.checked_add(1))
                    .unwrap_or(usize::MAX)
            };
            if count > MAX_VALUES {
                return Err(format!("Range exceeds maximum array size ({MAX_VALUES})").into());
            }
            Ok(range.map(Dynamic::from_int).collect())
        },
    );

    engine.register_fn("sum", |values: Array| -> Result<f64, Box<EvalAltResult>> {
        values.iter().try_fold(0.0, |acc, v| {
            Ok(acc
                + v.as_float()
                    .or_else(|_| v.as_int().map(|i| i as f64))
                    .map_err(|_| "sum expects numbers")?)
        })
    });
    engine.register_fn("mean", |values: Array| -> Result<f64, Box<EvalAltResult>> {
        if values.is_empty() {
            return Err("mean expects a non-empty numeric array".into());
        }
        let len = values.len() as f64;
        let total = values
            .iter()
            .try_fold(0.0, |acc, v| -> Result<f64, Box<EvalAltResult>> {
                Ok(acc
                    + v.as_float()
                        .or_else(|_| v.as_int().map(|i| i as f64))
                        .map_err(|_| "mean expects numbers")?)
            })?;
        Ok(total / len)
    });

    let mut source_keys: Vec<String> = sources.keys().cloned().collect();
    source_keys.sort();
    let source_keys = Arc::new(source_keys);
    engine.register_fn("sources", move || -> Array {
        source_keys.iter().map(|k| k.as_str().into()).collect()
    });

    engine.register_fn("vars", move || -> Array {
        saved_var_names.iter().map(|k| k.as_str().into()).collect()
    });

    engine.register_fn("clear_vars", move || {
        *reset_requested.lock().unwrap() = true;
    });

    let shared_sources = Arc::new(sources.clone());
    let doc_sources = Arc::clone(&shared_sources);
    let doc_inputs = Arc::clone(&dynamic_inputs);
    engine.register_fn("doc", move |source: &str| -> ReadResult {
        let entry = doc_sources
            .get(source)
            .ok_or_else(|| format!("Unknown source in this run: {source}"))?;
        record_dynamic_input(&doc_inputs, json!({"source": source, "path": "/"}));
        JsonView::at_pointer(Arc::clone(entry), "/")
    });

    let doc_ptr_sources = Arc::clone(&shared_sources);
    let doc_ptr_inputs = Arc::clone(&dynamic_inputs);
    engine.register_fn("doc", move |source: &str, pointer: &str| -> ReadResult {
        validate_pointer(pointer).map_err(|e| e.to_string())?;
        let entry = doc_ptr_sources
            .get(source)
            .ok_or_else(|| format!("Unknown source in this run: {source}"))?;
        record_dynamic_input(&doc_ptr_inputs, json!({"source": source, "path": pointer}));
        JsonView::at_pointer(Arc::clone(entry), pointer)
    });

    let val_sources = shared_sources;
    let val_inputs = dynamic_inputs;
    engine.register_fn(
        "values",
        move |source: &str, pointer: &str| -> Result<Array, Box<EvalAltResult>> {
            validate_pointer(pointer).map_err(|e| e.to_string())?;
            let entry = val_sources
                .get(source)
                .ok_or_else(|| format!("Unknown source in this run: {source}"))?;
            let mut count = 0;
            let resolved = resolve_numbers(entry, pointer, &mut count)
                .map_err(|e| format!("{source} at {pointer}: {e:#}"))?;
            let mut reference = json!({"source": source, "path": pointer});
            let dynamic = numbers_to_dynamic(resolved, &mut reference);
            record_dynamic_input(&val_inputs, reference);
            match dynamic.try_cast::<Array>() {
                Some(arr) => Ok(arr),
                None => Err("values expects an array or wildcard path".into()),
            }
        },
    );

    engine
}

fn record_dynamic_input(store: &Arc<Mutex<Vec<Value>>>, entry: Value) {
    let mut guard = store.lock().unwrap();
    if guard.len() < 64 && !guard.contains(&entry) {
        guard.push(entry);
    }
}

fn dynamic_to_json(value: &Dynamic, depth: usize, remaining_nodes: &mut usize) -> Result<Value> {
    ensure!(
        depth <= MAX_RESULT_DEPTH,
        "Calculation result exceeds maximum nesting depth ({MAX_RESULT_DEPTH})"
    );
    ensure!(
        *remaining_nodes > 0,
        "Calculation result has too many elements (maximum is {MAX_RESULT_NODES})"
    );
    *remaining_nodes -= 1;

    if value.is_unit() {
        return Ok(Value::Null);
    }
    if let Ok(b) = value.as_bool() {
        return Ok(Value::Bool(b));
    }
    if let Ok(i) = value.as_int() {
        return Ok(json!(i));
    }
    if let Ok(f) = value.as_float() {
        ensure!(f.is_finite(), "Expected a finite numeric result");
        return Ok(json!(f));
    }
    if let Some(s) = value.clone().try_cast::<ImmutableString>() {
        return Ok(Value::String(s.into()));
    }
    if let Ok(c) = value.as_char() {
        return Ok(Value::String(c.to_string()));
    }
    if let Some(items) = value.clone().try_cast::<Array>() {
        let mut out = Vec::with_capacity(items.len());
        for item in &items {
            out.push(dynamic_to_json(item, depth + 1, remaining_nodes)?);
        }
        return Ok(Value::Array(out));
    }
    if let Some(map) = value.clone().try_cast::<Map>() {
        let mut sorted = BTreeMap::new();
        for (k, v) in &map {
            sorted.insert(
                k.as_str().to_owned(),
                dynamic_to_json(v, depth + 1, remaining_nodes)?,
            );
        }
        return Ok(Value::Object(sorted.into_iter().collect()));
    }
    if let Some(view) = value.clone().try_cast::<JsonView>() {
        return json_value_bounded(view.value(), depth, remaining_nodes);
    }
    bail!(
        "Unsupported result type `{}`; return numbers, strings, booleans, arrays or object maps",
        value.type_name()
    )
}

fn json_value_bounded(value: &Value, depth: usize, remaining_nodes: &mut usize) -> Result<Value> {
    ensure!(
        depth <= MAX_RESULT_DEPTH,
        "Calculation result exceeds maximum nesting depth ({MAX_RESULT_DEPTH})"
    );
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => Ok(value.clone()),
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                ensure!(f.is_finite(), "Expected a finite numeric result");
            }
            Ok(value.clone())
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                ensure!(
                    *remaining_nodes > 0,
                    "Calculation result has too many elements (maximum is {MAX_RESULT_NODES})"
                );
                *remaining_nodes -= 1;
                out.push(json_value_bounded(item, depth + 1, remaining_nodes)?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(fields) => {
            let mut out = serde_json::Map::with_capacity(fields.len());
            for (k, v) in fields {
                ensure!(
                    *remaining_nodes > 0,
                    "Calculation result has too many elements (maximum is {MAX_RESULT_NODES})"
                );
                *remaining_nodes -= 1;
                out.insert(
                    k.clone(),
                    json_value_bounded(v, depth + 1, remaining_nodes)?,
                );
            }
            Ok(Value::Object(out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calculate(script: &str, bindings: Value) -> Result<Value> {
        let sources = HashMap::from([
            ("previous".into(), json!({"hit":20})),
            ("current".into(), json!({"hits":[6,19],"zero":0})),
        ]);
        let mut notebook = Notebook::default();
        notebook.sync_sources(&sources);
        let prepared =
            serde_json::from_value::<Calculation>(json!({"script":script,"bindings":bindings}))?
                .prepare(&sources)?;
        notebook.run(prepared, Vec::new())
    }

    #[test]
    fn named_inputs_keep_their_sources_and_work_in_any_order() {
        let before = json!({"name":"before","source":"previous","path":"/hit"});
        let hits = json!({"name":"hits","source":"current","path":"/hits"});
        for bindings in [json!([before, hits]), json!([hits, before])] {
            let answer = calculate("sum(hits) - before", bindings.clone()).unwrap();
            assert_eq!(answer, json!({"result":5.0,"inputs":bindings}));
        }
        let bindings = json!([hits,{"source":"previous","path":"/hit"}]);
        assert_eq!(
            calculate("x1 - sum(hits)", bindings).unwrap()["result"],
            -5.0
        );
    }

    #[test]
    fn invalid_inputs_identify_what_to_fix() {
        let binding = |name: &str, path: &str| json!({"name":name,"source":"current","path":path});
        for name in ["", "let", "a + b", "calls", "out", "last"] {
            assert!(
                calculate("1", json!([binding(name, "/zero")]))
                    .unwrap_err()
                    .to_string()
                    .contains("Invalid variable name"),
                "{name}"
            );
        }
        let err = calculate(
            "x1",
            json!([binding("x1","/hits"),{"source":"current","path":"/zero"}]),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Duplicate variable name for bindings[1]: x1")
        );
        let err = calculate("before", json!([binding("before", "/absent")])).unwrap_err();
        assert!(
            err.to_string()
                .contains("before (current at /absent): Missing numeric input")
        );
    }

    #[test]
    fn size_errors_identify_the_limit_exceeded() {
        let bindings = vec![json!({"source":"previous","path":"/hit"}); 17];
        let err = calculate("1", json!(bindings)).unwrap_err().to_string();
        assert!(err.contains("Received 17 bindings; maximum is 12"), "{err}");
        let err = calculate(&"1".repeat(2049), json!([]))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Script is 2049 bytes; maximum is 2048"),
            "{err}"
        );
    }

    #[test]
    fn a_single_wildcard_binds_numeric_rows_for_iteration() {
        let sources = HashMap::from([(
            "page".into(),
            json!({"rows":[{"hp":50},{"hp":200},{"hp":150}]}),
        )]);
        let request: Calculation = serde_json::from_value(json!({
            "script":"let peak = hp[0]; for value in hp { peak = max(peak, value); } 100.0 * (peak / hp[0] - 1.0)",
            "bindings":[{"name":"hp","source":"page","path":"/rows/*/hp"}]
        }))
        .unwrap();
        let value = request.prepare(&sources).unwrap().run(Vec::new()).unwrap();
        assert_eq!(value["result"], 300.0);
    }

    #[test]
    fn script_can_walk_large_responses_and_id_keyed_rooms() {
        let calls = vec![Arc::new(
            json!({"name":"get_endgame_seasons","args":{},"result":{
                "results":[{"unrelated":"x".repeat(4096)},{"rooms":{"a~/b":{"id":7,"hp":12.5}}}]
            }}),
        )];
        let request: Calculation = serde_json::from_value(json!({
            "bindings":[],
            "script":r#"
                let rooms = calls[-1].result.results[-1].rooms;
                fn collect(rooms) {
                    let rows = [];
                    for id in rooms.keys() { rows.push(rooms[id]); }
                    let output = [];
                    for row in rows { output.push([row.id, row.hp]); }
                    return output[0];
                }
                collect(rooms)
            "#
        }))
        .unwrap();
        let value = request
            .prepare(&HashMap::new())
            .unwrap()
            .run(calls)
            .unwrap();
        assert_eq!(value["result"], json!([7, 12.5]));
    }

    #[test]
    fn nested_wildcards_keep_exact_source_paths_in_value_order() {
        let sources = HashMap::from([(
            "page".into(),
            json!({"rows":[
                {"a~/b":{"values":[1,2]}}, {}, {"z":{"values":[5]}}
            ]}),
        )]);
        let request: Calculation = serde_json::from_value(json!({
            "script":"x0", "bindings":[{"source":"page","path":"/rows/*/*/values/*"}]
        }))
        .unwrap();
        let value = request.prepare(&sources).unwrap().run(vec![]).unwrap();
        assert_eq!(value["result"], json!([1.0, 2.0, 5.0]));
        assert_eq!(
            value["inputs"][0]["matches"],
            json!([
                {"path":"/rows/0/a~0~1b/values/0","value":1.0},
                {"path":"/rows/0/a~0~1b/values/1","value":2.0},
                {"path":"/rows/2/z/values/0","value":5.0}
            ])
        );
    }

    #[test]
    fn local_functions_and_collection_operations_respect_limits() {
        for script in [
            "fn recurse() { recurse() } recurse()",
            "let a=[]; for n in 0..513 { a.push(n); } len(a)",
            "eval(\"1 + 1\")",
        ] {
            assert!(calculate(script, json!([])).is_err(), "{script}");
        }
        let sources = HashMap::from([("page".into(), json!([vec![1; 257], vec![2; 256]]))]);
        let request: Calculation = serde_json::from_value(json!({
            "script":"sum(x0)", "bindings":[{"source":"page","path":"/*/*"}]
        }))
        .unwrap();
        assert!(
            request
                .prepare(&sources)
                .err()
                .unwrap()
                .to_string()
                .contains("Too many wildcard matches")
        );
    }

    #[test]
    fn wildcard_errors_identify_the_path_to_correct() {
        let sources = HashMap::from([(
            "page".into(),
            json!({"zones":[{"rooms":{"42":{"hp":20}}},{"rooms":{"42":{"hp":"unknown"}}}]}),
        )]);
        let error_at = |path: &str| {
            let request: Calculation = serde_json::from_value(json!({
                "script":"hp", "bindings":[{"name":"hp","source":"page","path":path}]
            }))
            .unwrap();
            request.prepare(&sources).err().unwrap().to_string()
        };
        for (path, message) in [
            (
                "/zones/*/rooms/*/hp",
                "At /zones/1/rooms/42/hp: Expected a numeric field",
            ),
            (
                "/zones/0/rooms/42/hp/*",
                "Wildcard expects an array or object at /zones/0/rooms/42/hp",
            ),
            ("/zones/*/rooms/43/hp", "Missing field at /zones/0/rooms/43"),
            (
                "/zones/*/rooms/42/hp",
                "At /zones/1/rooms/42/hp: Expected a numeric field",
            ),
        ] {
            let err = error_at(path);
            assert!(
                err.contains(&format!("bindings[0] hp (page at {path})")),
                "{err}"
            );
            assert!(err.contains(message), "{err}");
        }
    }

    #[test]
    fn full_rhai_and_jupyter_notebook_persist_state_across_cells() {
        let sources = HashMap::from([(
            "agents/1091/en/release_1.4.0_1/12/max".into(),
            json!({
                "name": "Miyabi",
                "base_stats": {"atk": 880, "def": 612},
                "hits": [{"mult": 120.5}, {"mult": 184.7}, {"mult": 95.3}]
            }),
        )]);
        let mut notebook = Notebook::default();
        notebook.sync_sources(&sources);

        let mut run_cell = |script: &str| {
            let prepared = serde_json::from_value::<Calculation>(json!({
                "script": script,
                "bindings": []
            }))
            .unwrap()
            .prepare(&sources)
            .unwrap();
            notebook.run(prepared, Vec::new())
        };

        // Cell 1: full Rhai stdlib (closures, map/filter, floor/round, 1..=3, doc/values, print).
        let cell1 = run_cell(
            r#"
            let src = sources()[0];
            let agent = doc(src);
            fn def_factor(level_coef, target_def, pen_ratio) {
                let eff = max(0, target_def * (1.0 - pen_ratio));
                level_coef / (level_coef + eff)
            }
            let mults = values(src, "/hits/*/mult").filter(|m| m >= 100.0).map(|m| m / 100.0);
            let steps = (1..=3).to_array().len();
            print(`Loaded ${agent.name} (${steps} steps)`);
            #{
                agent: agent.name,
                atk: agent.base_stats.atk,
                total_mult: (sum(mults) * 100.0).round() / 100.0,
                k_def: (def_factor(794.0, 953.0, 0.24) * 1000.0).floor() / 1000.0
            }
            "#,
        )
        .unwrap();
        assert_eq!(cell1["stdout"], json!(["Loaded Miyabi (3 steps)"]));
        assert_eq!(cell1["result"]["agent"], "Miyabi");
        assert_eq!(cell1["result"]["atk"], 880);
        assert_eq!(cell1["result"]["total_mult"], 3.05);
        assert_eq!(cell1["result"]["k_def"], 0.522);
        assert_eq!(cell1["inputs"].as_array().unwrap().len(), 2);

        // Cell 2: failed cell must roll back without corrupting saved vars/functions/out.
        assert!(run_cell("atk = 999999; 1.0 / 0.0").is_err());

        // Cell 3: reuses variables (`agent`), function (`def_factor`), `last` and `out[0]`.
        let cell3 = run_cell(
            r#"
            let buffed_atk = last.atk.to_float() * 2.5;
            let hit = (buffed_atk * out[0].total_mult * def_factor(794.0, 953.0, 0.24)).floor().to_int();
            #{ vars: vars(), hit: hit, has_atk: "atk" in agent.base_stats }
            "#,
        )
        .unwrap();
        assert_eq!(cell3["result"]["has_atk"], true);
        assert_eq!(cell3["result"]["hit"], 3509);
        assert!(
            cell3["result"]["vars"]
                .as_array()
                .unwrap()
                .contains(&json!("mults"))
        );
    }
}
