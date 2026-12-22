use std::sync::Arc;

use rhai::{Array, Dynamic, Engine, EvalAltResult, ImmutableString, Scope};
use serde_json::Value;

pub(super) type ReadResult = Result<Dynamic, Box<EvalAltResult>>;

// Keep the JSON shared. Indexing a field or iterating a batch should not copy an
// entire tool response into every Rhai variable that refers to it.
#[derive(Clone)]
pub(super) struct JsonView {
    root: Arc<Value>,
    path: String,
}

impl JsonView {
    pub(super) fn new(root: Arc<Value>, path: String) -> Self {
        Self { root, path }
    }

    pub(super) fn value(&self) -> &Value {
        self.root.pointer(&self.path).expect("existing JSON path")
    }

    pub(super) fn at_pointer(root: Arc<Value>, pointer: &str) -> ReadResult {
        if pointer.is_empty() || pointer == "/" {
            let view = Self::new(Arc::clone(&root), String::new());
            return view.materialize_value(&root, "");
        }
        if !pointer.starts_with('/') {
            return Err("JSON pointer must start with /".into());
        }
        let target = root
            .pointer(pointer)
            .ok_or_else(|| format!("Missing field at {pointer}"))?;
        let base = Self::new(Arc::clone(&root), String::new());
        base.materialize_value(target, pointer)
    }

    fn materialize_value(&self, value: &Value, next_path: &str) -> ReadResult {
        Ok(match value {
            Value::Null => Dynamic::UNIT,
            Value::Bool(b) => (*b).into(),
            Value::String(s) => s.as_str().into(),
            Value::Number(n) if n.is_f64() => n.as_f64().unwrap().into(),
            Value::Number(n) => n
                .as_i64()
                .ok_or("JSON integer exceeds the Rhai integer range")?
                .into(),
            // A bounded numeric array can be used by sum(), map(), filter(), or returned directly.
            Value::Array(a)
                if a.len() <= super::MAX_VALUES && a.iter().all(|n| n.is_i64() || n.is_f64()) =>
            {
                let numbers = a
                    .iter()
                    .map(|n| self.materialize_value(n, ""))
                    .collect::<Result<Array, _>>()?;
                Dynamic::from_array(numbers)
            }
            Value::Array(_) | Value::Object(_) => Dynamic::from(Self {
                root: Arc::clone(&self.root),
                path: next_path.to_owned(),
            }),
        })
    }

    fn child(&self, key: &str, value: &Value) -> ReadResult {
        let next_path = format!(
            "{}/{}",
            self.path,
            key.replace('~', "~0").replace('/', "~1")
        );
        self.materialize_value(value, &next_path)
    }

    fn field(&mut self, key: &str) -> ReadResult {
        let fields = self.value().as_object().ok_or("Expected a JSON object")?;
        fields
            .get(key)
            .map_or(Ok(Dynamic::UNIT), |v| self.child(key, v))
    }

    fn pointer(&mut self, rel: &str) -> ReadResult {
        if rel.is_empty() || rel == "/" {
            return Ok(Dynamic::from(self.clone()));
        }
        if !rel.starts_with('/') {
            return Err("JSON pointer must start with /".into());
        }
        let combined = format!("{}{rel}", self.path);
        let target = self
            .root
            .pointer(&combined)
            .ok_or_else(|| format!("Missing field at {rel}"))?;
        self.materialize_value(target, &combined)
    }

    fn item(&mut self, index: i64) -> ReadResult {
        self.item_at(index)
    }

    fn item_at(&self, index: i64) -> ReadResult {
        let items = self.value().as_array().ok_or("Expected a JSON array")?;
        let idx = if index < 0 {
            isize::try_from(index)
                .ok()
                .and_then(|offset| items.len().checked_add_signed(offset))
        } else {
            usize::try_from(index).ok()
        };
        let (Some(idx), Some(value)) = (idx, idx.and_then(|i| items.get(i))) else {
            return Err(
                format!("Index {index} outside JSON array of length {}", items.len()).into(),
            );
        };
        self.child(&idx.to_string(), value)
    }

    fn len(&mut self) -> i64 {
        match self.value() {
            Value::Array(a) => a.len() as i64,
            Value::Object(m) => m.len() as i64,
            _ => unreachable!("view of a JSON container"),
        }
    }

    fn is_empty(&mut self) -> bool {
        self.len() == 0
    }

    fn contains(&mut self, key: &str) -> bool {
        match self.value() {
            Value::Object(m) => m.contains_key(key),
            Value::Array(a) => a.iter().any(|v| v.as_str() == Some(key)),
            _ => false,
        }
    }

    fn keys(&mut self) -> Result<Array, Box<EvalAltResult>> {
        let fields = self
            .value()
            .as_object()
            .ok_or("keys expects a JSON object")?;
        if fields.len() > super::MAX_VALUES {
            return Err("Too many keys to materialize; iterate the object directly".into());
        }
        Ok(fields.keys().map(|key| key.as_str().into()).collect())
    }

    fn values(&mut self) -> Result<Array, Box<EvalAltResult>> {
        let fields = self
            .value()
            .as_object()
            .ok_or("values expects a JSON object")?;
        if fields.len() > super::MAX_VALUES {
            return Err("Too many values to materialize; iterate the object directly".into());
        }
        fields
            .iter()
            .map(|(key, val)| self.child(key, val))
            .collect()
    }

    fn preview(&mut self) -> ImmutableString {
        let raw = serde_json::to_string(self.value()).unwrap_or_else(|_| "<json>".into());
        if raw.len() <= 512 {
            raw.into()
        } else {
            let end = raw.floor_char_boundary(509);
            format!("{}…", &raw[..end]).into()
        }
    }
}

impl IntoIterator for JsonView {
    type Item = ReadResult;
    type IntoIter = Box<dyn Iterator<Item = ReadResult> + Send + Sync>;

    fn into_iter(self) -> Self::IntoIter {
        match self.value() {
            Value::Array(a) => Box::new((0..a.len() as i64).map(move |i| self.item_at(i))),
            Value::Object(m) => {
                let keys: Vec<_> = m.keys().cloned().collect();
                Box::new(keys.into_iter().map(|key| Ok(key.into())))
            }
            _ => unreachable!("view of a JSON container"),
        }
    }
}

pub(super) fn register(engine: &mut Engine) {
    engine
        .register_type_with_name::<JsonView>("JsonView")
        .register_indexer_get(JsonView::field)
        .register_indexer_get(JsonView::item)
        .register_fn("len", JsonView::len)
        .register_fn("is_empty", JsonView::is_empty)
        .register_fn("contains", JsonView::contains)
        .register_fn("keys", JsonView::keys)
        .register_fn("values", JsonView::values)
        .register_fn("pointer", JsonView::pointer)
        .register_fn("to_string", JsonView::preview)
        .register_fn("to_debug", JsonView::preview)
        .register_iterator_result::<JsonView, Dynamic>();
}

pub(super) fn bind_calls(scope: &mut Scope, history: Vec<Arc<Value>>) {
    let calls: Array = history
        .into_iter()
        .map(|root| Dynamic::from(JsonView::new(root, String::new())))
        .collect();
    scope.push_constant("calls", calls);
}
