// Developed against llama.cpp b9823
use super::{ProviderCore, UpstreamProvider, transform_with};

pub struct LlamacppProvider {
    core: ProviderCore,
}

impl LlamacppProvider {
    pub fn new(core: ProviderCore) -> Self {
        Self { core }
    }
}

fn remove_timings(v: &mut serde_json::Value) {
    if let Some(obj) = v.as_object_mut() {
        obj.remove("timings");
    }
}

impl UpstreamProvider for LlamacppProvider {
    fn core(&self) -> &ProviderCore {
        &self.core
    }

    fn transform_value(&self, body: &[u8], model_name: &str) -> Option<serde_json::Value> {
        transform_with(body, model_name, remove_timings)
    }
}
