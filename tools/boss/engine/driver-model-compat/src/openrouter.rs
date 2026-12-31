//! OpenRouter trial model vocabulary shared by dispatch and the command line.
//!
//! [`openrouter_model_table!`] is the one list of pinned models. The id and
//! option constants, [`OpenRouterModelId`], [`ALL_MODELS`] and
//! [`normalize_model`] are all generated from it. The driver matches
//! exhaustively on [`OpenRouterModelId`], so a row without a model definition
//! does not compile.

macro_rules! openrouter_model_table {
    ($($variant:ident => $id_const:ident, $option_const:ident, $id:literal;)+) => {
        $(
            pub const $id_const: &str = $id;
            pub const $option_const: &str = concat!("openrouter/", $id);
        )+

        /// One pinned model.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum OpenRouterModelId {
            $($variant,)+
        }

        impl OpenRouterModelId {
            /// Every row of the table.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// Canonical OpenRouter model id.
            pub const fn id(self) -> &'static str {
                match self {
                    $(Self::$variant => $id_const,)+
                }
            }

            /// The `--model` string opencode takes.
            pub const fn option(self) -> &'static str {
                match self {
                    $(Self::$variant => $option_const,)+
                }
            }

            /// Look up a row by canonical id or opencode option.
            pub fn parse(model: &str) -> Option<Self> {
                match model {
                    $($id_const | $option_const => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        pub const ALL_MODELS: &[&str] = &[$($id_const,)+];
    };
}

openrouter_model_table! {
    DeepSeekFlash => DEEPSEEK_FLASH_MODEL, DEEPSEEK_FLASH_MODEL_OPTION, "deepseek/deepseek-v4.1-flash-1214";
    Ergo => ERGO_MODEL, ERGO_MODEL_OPTION, "amazon/ergo-1.0";
}

/// Default model used when no model override is pinned (DeepSeek V4.1 Flash).
/// Automatic routing continues to use this model until a separate change adds
/// a share for Ergo.
pub const MODEL: &str = DEEPSEEK_FLASH_MODEL;
pub const MODEL_OPTION: &str = DEEPSEEK_FLASH_MODEL_OPTION;

/// Normalize an accepted OpenRouter model id or opencode option string to its
/// canonical OpenRouter model id.
pub fn normalize_model(model: &str) -> Option<&'static str> {
    OpenRouterModelId::parse(model).map(OpenRouterModelId::id)
}

pub fn accepts_model(model: &str) -> bool {
    normalize_model(model).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_table_row_is_accepted_by_canonical_and_qualified_id() {
        for &model in OpenRouterModelId::ALL {
            for name in [model.id(), model.option()] {
                assert_eq!(normalize_model(name), Some(model.id()), "{name}");
                assert!(accepts_model(name), "{name}");
            }
        }
        assert!(!accepts_model("amazon/ergo-9"));
    }
}
