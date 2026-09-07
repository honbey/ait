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

    fn transform_response(&self, body: &[u8], model_name: &str) -> Vec<u8> {
        transform_with(body, model_name, remove_timings)
    }
}
