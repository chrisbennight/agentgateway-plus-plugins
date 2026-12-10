//! The prices agentgateway applies must be exactly our price list's token prices
//! (`crates/price-list`).
//!
//! agentgateway reads custom prices from `config.modelCatalog`: a list of sources, each a file,
//! a JSON text, or a catalog written inline as YAML, laid over its built-in prices in order. This
//! check accepts one form only, a single inline catalog holding, for each provider and model of
//! the price list, a `rates` mapping with the same rates:
//!
//! ```yaml
//! modelCatalog:
//! - inline:
//!     providers:
//!       custom:
//!         models:
//!           general-chat:
//!             rates: {input: "0.15", output: "0.60"}
//! ```
//!
//! Anything else is refused, naming the setting: a model or rate the price list does not have, a
//! model or rate it has that is missing, a rate that differs (compared by value, so `"0.6"` and
//! `"0.60"` agree), and any other source or setting, such as a file, `metadata` (which would make
//! the entry a base catalog in place of the built-in prices), or price tiers, whose prices the
//! price list does not set.

use price_list::{PriceList, Rate, RateKind};
use yaml_rust2::{Yaml, YamlLoader};

use crate::{Problem, problem};

/// Checks that the configuration's `config.modelCatalog` holds exactly the token prices of
/// `prices`. A file that is not one valid YAML document gets no problems here; [`crate::check`]
/// reports it.
pub fn check_prices(text: &str, prices: &PriceList) -> Vec<Problem> {
    let Ok(documents) = YamlLoader::load_from_str(text) else {
        return Vec::new();
    };
    let [root] = documents.as_slice() else {
        return Vec::new();
    };
    let mut problems = Vec::new();
    let catalog = &root["config"]["modelCatalog"];
    let base = "config.modelCatalog";
    if prices.tokens().is_empty() {
        let empty = match catalog {
            Yaml::BadValue | Yaml::Null => true,
            Yaml::Array(items) => items.is_empty(),
            _ => false,
        };
        if !empty {
            problems.push(problem(
                base,
                "must be left out or empty: the price list has no token prices".to_owned(),
            ));
        }
        return problems;
    }
    let Yaml::Array(sources) = catalog else {
        problems.push(problem(
            base,
            "must be a list with one `inline` entry holding the price list's token prices"
                .to_owned(),
        ));
        return problems;
    };
    let [source] = sources.as_slice() else {
        problems.push(problem(
            base,
            "must hold exactly one entry, an `inline` catalog with the price list's token \
             prices: prices from any other source would not match the price list"
                .to_owned(),
        ));
        return problems;
    };
    let base = format!("{base}[0]");
    let Some(inline) = only_key(source, &base, "inline", &mut problems) else {
        return problems;
    };
    let base = format!("{base}.inline");
    if !matches!(inline, Yaml::Hash(_)) {
        problems.push(problem(
            &base,
            "must be written as YAML mappings (providers, models, rates), so it can be compared \
             with the price list"
                .to_owned(),
        ));
        return problems;
    }
    let Some(providers) = only_key(inline, &base, "providers", &mut problems) else {
        return problems;
    };
    let base = format!("{base}.providers");
    let Yaml::Hash(providers) = providers else {
        problems.push(problem(
            &base,
            "must map each provider to its models".to_owned(),
        ));
        return problems;
    };

    // Every model the configuration prices must be in the price list, with the same rates.
    let mut seen = Vec::new();
    for (provider, entry) in providers {
        let Some(provider) = provider.as_str() else {
            problems.push(problem(&base, "provider names must be text".to_owned()));
            continue;
        };
        let place = format!("{base}.{provider}");
        let Some(models) = only_key(entry, &place, "models", &mut problems) else {
            continue;
        };
        let place = format!("{place}.models");
        let Yaml::Hash(models) = models else {
            problems.push(problem(
                &place,
                "must map each model to its rates".to_owned(),
            ));
            continue;
        };
        for (model, entry) in models {
            let Some(model) = model.as_str() else {
                problems.push(problem(&place, "model names must be text".to_owned()));
                continue;
            };
            let place = format!("{place}.{model}");
            let key = price_list::ModelKey {
                provider: provider.to_owned(),
                model: model.to_owned(),
            };
            seen.push(key.clone());
            let Some(expected) = prices.tokens().get(&key) else {
                problems.push(problem(
                    &place,
                    "is not in the price list: add it there, or remove it here".to_owned(),
                ));
                continue;
            };
            let Some(rates) = only_key(entry, &place, "rates", &mut problems) else {
                continue;
            };
            let place = format!("{place}.rates");
            let Yaml::Hash(rates) = rates else {
                problems.push(problem(
                    &place,
                    "must map each rate to its price".to_owned(),
                ));
                continue;
            };
            for (name, value) in rates {
                let Some(name) = name.as_str() else {
                    problems.push(problem(&place, "rate names must be text".to_owned()));
                    continue;
                };
                let here = format!("{place}.{name}");
                let Some(kind) = RateKind::from_catalog_name(name) else {
                    problems.push(problem(
                        &here,
                        "is a rate the price list cannot set; remove it".to_owned(),
                    ));
                    continue;
                };
                match (value.as_str().and_then(Rate::parse), expected.get(&kind)) {
                    (_, None) => problems.push(problem(
                        &here,
                        format!(
                            "is not in the price list: add `{}` there, or remove it here",
                            kind.file_name()
                        ),
                    )),
                    (None, Some(_)) => problems.push(problem(
                        &here,
                        "must be the price as decimal text in quotes, such as \"0.15\"".to_owned(),
                    )),
                    (Some(rate), Some(listed)) if rate != *listed => {
                        problems.push(problem(&here, "differs from the price list".to_owned()))
                    }
                    (Some(_), Some(_)) => {}
                }
            }
            for kind in expected.keys() {
                if !rates.contains_key(&Yaml::String(kind.catalog_name().to_owned())) {
                    problems.push(problem(
                        &format!("{place}.{}", kind.catalog_name()),
                        "is missing: the price list sets this rate".to_owned(),
                    ));
                }
            }
        }
    }
    // Every model the price list prices must be in the configuration.
    for key in prices.tokens().keys() {
        if !seen.contains(key) {
            problems.push(problem(
                &format!("{base}.{}.models.{}", key.provider, key.model),
                "is missing: the price list prices this model".to_owned(),
            ));
        }
    }
    problems
}

/// The value of `key` in the mapping `node`, which must have no other key. Problems are named
/// under `base`.
fn only_key<'a>(
    node: &'a Yaml,
    base: &str,
    key: &str,
    problems: &mut Vec<Problem>,
) -> Option<&'a Yaml> {
    let Yaml::Hash(entries) = node else {
        problems.push(problem(
            base,
            format!("must be a mapping with `{key}` only"),
        ));
        return None;
    };
    for name in entries.keys() {
        if name.as_str() != Some(key) {
            let shown = name.as_str().unwrap_or("(key that is not text)");
            problems.push(problem(
                &format!("{base}.{shown}"),
                format!(
                    "must not be set: only `{key}` is allowed here, because the price list \
                     sets nothing else"
                ),
            ));
        }
    }
    let value = &node[key];
    if value.is_badvalue() {
        problems.push(problem(&format!("{base}.{key}"), "must be set".to_owned()));
        return None;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../../../examples/agentgateway/config.yaml");
    const EXAMPLE_PRICES: &str = include_str!("../../../examples/companion/prices.toml");

    fn prices(text: &str) -> PriceList {
        PriceList::parse(text.as_bytes()).expect("a valid price list")
    }

    fn problems(config: &str, list: &str) -> Vec<(String, String)> {
        check_prices(config, &prices(list))
            .into_iter()
            .map(|problem| (problem.setting, problem.rule))
            .collect()
    }

    fn settings(config: &str, list: &str) -> Vec<String> {
        problems(config, list)
            .into_iter()
            .map(|(setting, _)| setting)
            .collect()
    }

    const MODELS: &str = "config.modelCatalog[0].inline.providers.custom.models";

    #[test]
    fn the_example_configuration_holds_exactly_the_example_price_list() {
        assert_eq!(problems(EXAMPLE, EXAMPLE_PRICES), vec![]);
    }

    #[test]
    fn rates_are_compared_by_value() {
        let config = EXAMPLE.replace("output: \"0.60\"", "output: \"0.6\"");
        assert_ne!(config, EXAMPLE);
        assert_eq!(problems(&config, EXAMPLE_PRICES), vec![]);
    }

    #[test]
    fn each_difference_is_named() {
        let cases = [
            (
                EXAMPLE.replace("input: \"0.15\"", "input: \"0.16\""),
                format!("{MODELS}.general-chat.rates.input"),
            ),
            (
                EXAMPLE.replace("input: \"0.15\"", "input: 0.15"),
                format!("{MODELS}.general-chat.rates.input"),
            ),
            (
                EXAMPLE.replace(
                    "{input: \"0.02\", output: \"0\"}",
                    "{input: \"0.02\", output: \"0\", cacheRead: \"0.01\"}",
                ),
                format!("{MODELS}.general-embed.rates.cacheRead"),
            ),
            (
                EXAMPLE.replace(
                    "{input: \"0.02\", output: \"0\"}",
                    "{input: \"0.02\", output: \"0\", perPage: \"0.01\"}",
                ),
                format!("{MODELS}.general-embed.rates.perPage"),
            ),
            (
                EXAMPLE.replace("{input: \"0.02\", output: \"0\"}", "{input: \"0.02\"}"),
                format!("{MODELS}.general-embed.rates.output"),
            ),
            (
                EXAMPLE.replace(
                    "            general-embed:\n              rates: {input: \"0.02\", output: \"0\"}\n",
                    "",
                ),
                format!("{MODELS}.general-embed"),
            ),
            (
                EXAMPLE.replace(
                    "            general-embed:\n",
                    "            other-model:\n              rates: {input: \"1\", output: \"1\"}\n            general-embed:\n",
                ),
                format!("{MODELS}.other-model"),
            ),
            (
                EXAMPLE.replace(
                    "            general-embed:\n              rates:",
                    "            general-embed:\n              tiers: []\n              rates:",
                ),
                format!("{MODELS}.general-embed.tiers"),
            ),
            (
                EXAMPLE.replace(
                    "  - inline:\n      providers:",
                    "  - inline:\n      metadata: {}\n      providers:",
                ),
                "config.modelCatalog[0].inline.metadata".to_owned(),
            ),
            (
                EXAMPLE.replace(
                    "  modelCatalog:\n",
                    "  modelCatalog:\n  - file: /etc/agentgateway/prices.json\n",
                ),
                "config.modelCatalog".to_owned(),
            ),
            (
                EXAMPLE.replace("  modelCatalog:\n", "  notModelCatalog:\n"),
                "config.modelCatalog".to_owned(),
            ),
        ];
        for (config, setting) in cases {
            assert_ne!(config, EXAMPLE, "{setting}: the edit applies");
            let found = settings(&config, EXAMPLE_PRICES);
            assert!(found.contains(&setting), "{setting} not in {found:?}");
        }
    }

    #[test]
    fn a_price_list_change_must_reach_the_configuration() {
        let list = EXAMPLE_PRICES.replace("input = \"15\"", "input = \"16\"");
        assert_eq!(
            settings(EXAMPLE, &list),
            vec![format!("{MODELS}.frontier-large.rates.input")]
        );
        let list = format!(
            "{EXAMPLE_PRICES}\n[tokens.openai.gpt-4o-mini]\ninput = \"1\"\noutput = \"2\"\n"
        );
        assert_eq!(
            settings(EXAMPLE, &list),
            vec!["config.modelCatalog[0].inline.providers.openai.models.gpt-4o-mini".to_owned()]
        );
    }

    #[test]
    fn an_empty_price_list_allows_no_catalog_only() {
        assert_eq!(
            settings(EXAMPLE, ""),
            vec!["config.modelCatalog".to_owned()]
        );
        let without = EXAMPLE.replace("  modelCatalog:\n", "  notModelCatalog:\n");
        assert_eq!(settings(&without, ""), Vec::<String>::new());
        assert_eq!(
            settings("config:\n  modelCatalog: []\n", ""),
            Vec::<String>::new()
        );
    }

    #[test]
    fn values_are_never_repeated_in_problems() {
        let config = EXAMPLE.replace("input: \"0.15\"", "input: \"0.123456\"");
        for (_, rule) in problems(&config, EXAMPLE_PRICES) {
            assert!(
                !rule.contains("0.123456") && !rule.contains("0.15"),
                "{rule}"
            );
        }
    }
}
