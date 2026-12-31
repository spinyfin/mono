//! OpenRouter trial model vocabulary shared by dispatch and the command line.

pub const DEEPSEEK_FLASH_MODEL: &str = "deepseek/deepseek-v4.1-flash-1214";
pub const DEEPSEEK_FLASH_MODEL_OPTION: &str = "openrouter/deepseek/deepseek-v4.1-flash-1214";
pub const ERGO_MODEL: &str = "amazon/ergo-1.0";
pub const ERGO_MODEL_OPTION: &str = "openrouter/amazon/ergo-1.0";

/// Default model used when no model override is pinned (DeepSeek V4.1 Flash).
/// Automatic routing continues to use this model until a separate change adds
/// a share for Ergo.
pub const MODEL: &str = DEEPSEEK_FLASH_MODEL;
pub const MODEL_OPTION: &str = DEEPSEEK_FLASH_MODEL_OPTION;

pub const ALL_MODELS: &[&str] = &[DEEPSEEK_FLASH_MODEL, ERGO_MODEL];

/// Normalize an accepted OpenRouter model id or opencode option string to its
/// canonical OpenRouter model id.
pub fn normalize_model(model: &str) -> Option<&'static str> {
    match model {
        DEEPSEEK_FLASH_MODEL | DEEPSEEK_FLASH_MODEL_OPTION => Some(DEEPSEEK_FLASH_MODEL),
        ERGO_MODEL | ERGO_MODEL_OPTION => Some(ERGO_MODEL),
        _ => None,
    }
}

pub fn accepts_model(model: &str) -> bool {
    normalize_model(model).is_some()
}
