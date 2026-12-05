use derive_builder::Builder;
use reqwest::header::{AUTHORIZATION, HeaderMap};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

const OLLAMA_API_BASE: &str = "http://localhost:11434/v1";

#[derive(Clone, Debug, Deserialize, Builder)]
#[serde(default)]
pub struct OllamaConfig {
    api_base: String,
    api_key: SecretString,
}

impl OllamaConfig {
    pub fn builder() -> OllamaConfigBuilder {
        OllamaConfigBuilder::default()
    }

    pub fn with_api_base(&mut self, api_base: &str) -> &mut Self {
        self.api_base = api_base.to_string();

        self
    }
}

impl Default for OllamaConfig {
    fn default() -> Self {
        Self {
            api_base: OLLAMA_API_BASE.to_string(),
            api_key: std::env::var("OLLAMA_API_KEY")
                .unwrap_or_else(|_| String::new())
                .into(),
        }
    }
}

impl async_openai::config::Config for OllamaConfig {
    fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();

        let api_key = self.api_key.expose_secret();
        if !api_key.is_empty()
            && let Ok(header_value) = format!("Bearer {api_key}").parse()
        {
            headers.insert(AUTHORIZATION, header_value);
        }

        headers
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.api_base, path)
    }

    fn api_base(&self) -> &str {
        &self.api_base
    }

    fn api_key(&self) -> &SecretString {
        &self.api_key
    }

    fn query(&self) -> Vec<(&str, &str)> {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use async_openai::config::Config as _;
    use reqwest::header::AUTHORIZATION;

    use super::*;

    #[test]
    fn test_headers_includes_authorization_when_api_key_set() {
        let config = OllamaConfig::builder()
            .api_base(OLLAMA_API_BASE.to_string())
            .api_key(SecretString::from("test-key".to_string()))
            .build()
            .unwrap();

        let headers = config.headers();
        assert_eq!(
            headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()),
            Some("Bearer test-key")
        );
    }

    #[test]
    fn test_headers_omits_authorization_when_api_key_empty() {
        let config = OllamaConfig::builder()
            .api_base(OLLAMA_API_BASE.to_string())
            .api_key(SecretString::from(String::new()))
            .build()
            .unwrap();

        let headers = config.headers();
        assert!(headers.get(AUTHORIZATION).is_none());
    }
}
