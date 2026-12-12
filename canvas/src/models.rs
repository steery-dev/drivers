//! The canvas's models, each in its role (API.md §6.1, §8.1), and `models`: the one model a
//! canvas session is, and whether Claude answers here, by the check of
//! [`crate::claude::Source::check`].

use steery_sdk::wire::harness::{Model, Models};

use crate::claude::Source;
use crate::transcript::PROVIDER;

/// One role and the model it runs: its variable, else its default.
pub struct Role {
    pub role: &'static str,
    variable: &'static str,
    default: &'static str,
}

impl Role {
    pub fn model(&self) -> String {
        std::env::var(self.variable)
            .ok()
            .filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| self.default.to_owned())
    }
}

pub const SKETCHER: Role = Role {
    role: "sketcher",
    variable: "CANVAS_SKETCH_MODEL",
    default: "claude-haiku-5-5",
};
pub const PLOTTER: Role = Role {
    role: "plotter",
    variable: "CANVAS_PLOTTER_MODEL",
    default: "claude-sonnet-5-5",
};
pub const SIMPLIFIER: Role = Role {
    role: "simplifier",
    variable: "CANVAS_SIMPLIFIER_MODEL",
    default: "claude-sonnet-5-5",
};

/// `models`: the plotter's model alone. A canvas session is its plotter, which writes the
/// reply; the sketcher draws unsettled partials and the simplifier compacts the board. Steery
/// names a listed model in each start, so the one listed is the one a start may name
/// ([`crate::drive::start`]).
pub async fn models() -> Models {
    let signed_in = Source::read().check().await.is_none();
    let model = PLOTTER.model();
    Models {
        models: vec![Model {
            provider: Some(PROVIDER.into()),
            // Steery keeps a model's label to 64 characters: the defaults read 45.
            label: Some(format!("{model} ({} sketches)", SKETCHER.model())),
            model,
            thinking: Vec::new(),
            cost: None,
            runs: Vec::new(),
            access: None,
        }],
        unlisted: None,
        watch: Vec::new(),
        signed_in: Some(signed_in),
        signed_in_at: None,
    }
}
