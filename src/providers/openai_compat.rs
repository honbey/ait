use super::{ProviderCore, UpstreamProvider};

pub struct OpenAICompatProvider {
    core: ProviderCore,
}

impl OpenAICompatProvider {
    pub fn new(core: ProviderCore) -> Self {
        Self { core }
    }
}

#[async_trait::async_trait]
impl UpstreamProvider for OpenAICompatProvider {
    fn core(&self) -> &ProviderCore {
        &self.core
    }
}
