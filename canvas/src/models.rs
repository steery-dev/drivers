//! The canvas's models, each in its role (API.md §6.1, §8.1), and `models`: the one model a
//! canvas session is, and whether its family answers here, by the check of
//! [`crate::access::Access::check`].
//!
//! A role's variable names its model, and the model's name picks its family
//! ([`crate::access::Family`]). Without one, the access that is here picks the default, in
//! this order: an Anthropic gateway or key runs Claude; else a Google key runs Gemini; else
//! a plan (`claude` on `PATH`) runs Claude; else none, and Claude's names the notice.

use std::path::Path;

use steery_sdk::wire::harness::{Model, Models};

use crate::access::{Access, Family};

/// The longest label Steery keeps for a model, in characters.
const LABEL: usize = 64;

/// One role and the model it runs: its variable, else its default by the access here.
pub struct Role {
    pub role: &'static str,
    variable: &'static str,
    claude: &'static str,
    gemini: &'static str,
}

impl Role {
    pub fn model(&self, access: &Access) -> String {
        std::env::var(self.variable)
            .ok()
            .filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| self.default(access).to_owned())
    }

    /// Its default: Claude's where an Anthropic gateway or key is here, else Gemini's where a
    /// Google key is, else Claude's (a plan, or none).
    fn default(&self, access: &Access) -> &'static str {
        match access.direct() || access.google.is_none() {
            true => self.claude,
            false => self.gemini,
        }
    }
}

pub const SKETCHER: Role = Role {
    role: "sketcher",
    variable: "CANVAS_SKETCH_MODEL",
    claude: "claude-haiku-5-5",
    gemini: "gemini-4-hydrogen",
};
pub const PLOTTER: Role = Role {
    role: "plotter",
    variable: "CANVAS_PLOTTER_MODEL",
    claude: "claude-sonnet-5-6",
    gemini: "gemini-4-neon",
};
pub const SIMPLIFIER: Role = Role {
    role: "simplifier",
    variable: "CANVAS_SIMPLIFIER_MODEL",
    claude: "claude-sonnet-5-6",
    gemini: "gemini-4-neon",
};

/// `models`: the plotter's model alone. A canvas session is its plotter, which writes the
/// reply; the sketcher draws unsettled partials and the simplifier compacts the board. Steery
/// names a listed model in each start, so the one listed is the one a start may name
/// ([`crate::drive::start`]).
pub async fn models(home: &Path) -> Models {
    let access = Access::read(home);
    listed(&access, PLOTTER.model(&access)).await
}

/// [`models`] on `access`, its plotter's model `model`.
async fn listed(access: &Access, model: String) -> Models {
    let signed_in = access.check(&model).await.is_none();
    let road_access = access.road_access(&model);
    Models {
        models: vec![Model {
            provider: Some(Family::of(&model).provider().into()),
            label: Some(label(&model, &SKETCHER.model(access))),
            model,
            thinking: Vec::new(),
            cost: None,
            runs: Vec::new(),
            access: road_access,
        }],
        unlisted: None,
        watch: Vec::new(),
        signed_in: Some(signed_in),
        signed_in_at: None,
    }
}

/// `capacity` (protocol 26): the plotter's model of [`models`], its vendor the family that
/// runs it and its id the vendor's own (the canvas calls the vendor's API by it), and one
/// identity at that vendor, signed in where the canvas reaches it. The canvas names no account
/// and counts nothing, so the identity has no account and no bucket: it reads `unknown`. The
/// model says whether the canvas reaches the endpoint its calls go to ([`Access::road`]),
/// probed while it checks the access.
pub async fn capacity(home: &Path) -> steery_sdk::wire::capacity::Capacity {
    let access = Access::read(home);
    let model = PLOTTER.model(&access);
    let (endpoint, proxies) = access.road(&model);
    let (listed, reach) = tokio::join!(
        listed(&access, model),
        steery_driver_common::reach::at(endpoint, &proxies)
    );
    let vendor = listed
        .models
        .first()
        .and_then(|model| model.provider.clone())
        .unwrap_or_else(|| Family::Anthropic.provider().to_owned());
    steery_driver_common::capacity::of_models(
        listed,
        &vendor,
        |model| Some(model.to_owned()),
        None,
        reach,
    )
}

/// `<plotter> (<sketcher> sketches)`, within Steery's 64 characters: the defaults read 45 and
/// 42. Names too long for it leave the plotter alone, cut to fit.
fn label(plotter: &str, sketcher: &str) -> String {
    let label = format!("{plotter} ({sketcher} sketches)");
    match label.chars().count() <= LABEL {
        true => label,
        false => plotter.chars().take(LABEL).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::{Direct, Google, Source};

    fn access(claude: Source, google: bool) -> Access {
        Access {
            claude,
            google: google.then(|| Google::new("key".into())),
            home: None,
        }
    }

    /// An Anthropic key outranks a Google key; a Google key outranks a plan on `PATH`; a plan
    /// alone runs Claude; no access names Claude's, for its notice.
    #[test]
    fn the_access_here_picks_the_defaults() {
        let key = || Source::Direct(Direct::key("k".into()));
        let plan = || Source::Plan("claude".into());
        let claude = ("claude-sonnet-5-6", "claude-haiku-5-5");
        let gemini = ("gemini-4-neon", "gemini-4-hydrogen");
        for (source, google, (plotter, sketcher)) in [
            (key(), false, claude),
            (key(), true, claude),
            (plan(), true, gemini),
            (plan(), false, claude),
            (Source::None, true, gemini),
            (Source::None, false, claude),
        ] {
            let access = access(source, google);
            assert_eq!(PLOTTER.default(&access), plotter);
            assert_eq!(SIMPLIFIER.default(&access), plotter);
            assert_eq!(SKETCHER.default(&access), sketcher);
        }
    }

    #[test]
    fn the_name_picks_the_family_and_the_label_fits() {
        assert_eq!(Family::of("gemini-4-neon"), Family::Google);
        assert_eq!(Family::of("claude-sonnet-5-6"), Family::Anthropic);
        assert_eq!(Family::of("my-gemini-gateway"), Family::Anthropic);
        assert_eq!(
            label("gemini-4-neon", "gemini-4-hydrogen"),
            "gemini-4-neon (gemini-4-hydrogen sketches)"
        );
        assert_eq!(
            label("claude-sonnet-5-6", "claude-haiku-5-5")
                .chars()
                .count(),
            45
        );
        let long = "gemini-4-neon-with-a-very-long-name-that-cannot-fit-in-a-label-at-all";
        assert!(label(long, "gemini-4-hydrogen").chars().count() <= LABEL);
    }

    #[test]
    fn road_access_reports_configured_maker_and_none() {
        use steery_sdk::wire::harness::Access as RoadAccess;
        let direct_key = access(Source::Direct(Direct::key("k".into())), false);
        assert_eq!(
            direct_key.road_access("claude-sonnet-5-6"),
            Some(RoadAccess::Maker)
        );
        let gemini = access(Source::None, true);
        assert_eq!(gemini.road_access("gemini-4-neon"), Some(RoadAccess::Maker));
        assert_eq!(gemini.road_access("claude-sonnet-5-6"), None);
    }
}
