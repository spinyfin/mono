//! Dated OpenRouter trial vocabulary shared by dispatch and the command line.

pub const MODEL: &str = "deepseek/deepseek-v4.1-flash-1214";
pub const MODEL_OPTION: &str = "openrouter/deepseek/deepseek-v4.1-flash-1214";

pub fn accepts_model(model: &str) -> bool {
    model == MODEL || model == MODEL_OPTION
}
