// Developed against Ollama 0.30.10
use super::{ProviderCore, UpstreamProvider, transform_with};

pub struct OllamaProvider {
    core: ProviderCore,
}

impl OllamaProvider {
    pub fn new(core: ProviderCore) -> Self {
        Self { core }
    }
}

fn rename_reasoning_key(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            if let Some(val) = map.remove("reasoning") {
                map.insert("reasoning_content".to_string(), val);
            }
            for (_key, val) in map.iter_mut() {
                rename_reasoning_key(val);
            }
        }
        serde_json::Value::Array(arr) => {
            for val in arr.iter_mut() {
                rename_reasoning_key(val);
            }
        }
        _ => {}
    }
}

impl UpstreamProvider for OllamaProvider {
    fn core(&self) -> &ProviderCore {
        &self.core
    }

    fn transform_value(&self, body: &[u8], model_name: &str) -> Option<serde_json::Value> {
        transform_with(body, model_name, rename_reasoning_key)
    }
}
