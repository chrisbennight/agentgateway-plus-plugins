//! The MCP demo of `examples/mcp`.

use yaml_rust2::{Yaml, YamlLoader};

use crate::repository;

/// The YAML file at `path` in the repository.
fn read(path: &str) -> Yaml {
    let text = std::fs::read_to_string(repository().join(path)).expect(path);
    YamlLoader::load_from_str(&text).expect("YAML").remove(0)
}

/// The demo's gateway file has its own servers, sign-in addresses and key. The rest is the example
/// for a real deployment, so what the demo shows also holds there.
#[test]
fn the_demo_gateway_works_like_the_example() {
    let demo = read("examples/mcp/gateway.yaml");
    let example = read("examples/agentgateway/mcp.yaml");
    for part in [
        "config",
        "frontendPolicies",
        "gateways",
        "services",
        "workloads",
    ] {
        assert!(!example[part].is_badvalue(), "{part}");
        assert_eq!(demo[part], example[part], "{part}");
    }
    let routes = |file: &Yaml| file["routes"].as_vec().expect("routes").clone();
    let (demo, example) = (routes(&demo), routes(&example));
    assert_eq!(demo.len(), example.len());
    for (demo, example) in demo.iter().zip(&example) {
        let name = example["name"].as_str().expect("a name");
        assert_eq!(demo["name"], example["name"]);
        // The check relay has no MCP servers or sign-in: all of it is the same.
        if example["backends"][0]["mcp"].is_badvalue() {
            assert_eq!(demo, example, "{name}");
            continue;
        }
        assert_eq!(demo["matches"], example["matches"], "{name}");
        let names = |route: &Yaml| -> Vec<Yaml> {
            let policies = route["policies"].as_hash().expect("policies");
            policies.keys().cloned().collect()
        };
        assert_eq!(names(demo), names(example), "{name}");
        for policy in names(example) {
            let policy = policy.as_str().expect("a name");
            let [demo, example] =
                [demo, example].map(|route| without_addresses_and_keys(&route["policies"][policy]));
            assert_eq!(demo, example, "{name} {policy}");
        }
        // Everything but the servers themselves.
        let backend = |route: &Yaml| {
            let mut backend = route["backends"][0].as_hash().expect("a backend").clone();
            let mcp = Yaml::String("mcp".to_owned());
            let mut servers = backend.remove(&mcp).and_then(Yaml::into_hash).expect("mcp");
            let targets = servers.remove(&Yaml::String("targets".to_owned()));
            assert!(targets.is_some(), "{name}");
            (backend, servers)
        };
        assert_eq!(backend(demo), backend(example), "{name}");
    }
}

/// An MCP gateway has the model gateway's check relay, so that a companion instance can restart
/// while the other answers. `check_relay` and `rolling` test how the relay behaves.
#[test]
fn the_mcp_files_check_through_the_model_gateways_check_relay() {
    let relay = |file: &Yaml| {
        let routes = file["routes"].as_vec().expect("routes");
        let relay = routes
            .iter()
            .find(|route| route["name"].as_str() == Some("check-relay"));
        relay.expect("the check relay").clone()
    };
    let models = read("examples/agentgateway/config.yaml");
    for path in [
        "examples/agentgateway/mcp.yaml",
        "examples/mcp/gateway.yaml",
    ] {
        let file = read(path);
        assert_eq!(relay(&file), relay(&models), "{path}");
        assert_eq!(
            file["gateways"]["checks"], models["gateways"]["checks"],
            "{path}"
        );
        for part in ["services", "workloads"] {
            assert_eq!(file[part], check_port_only(&models[part]), "{path} {part}");
        }
        let mut processors = 0;
        for route in file["routes"].as_vec().expect("routes") {
            let Some(checks) = route["policies"]["mcpGuardrails"]["processors"].as_vec() else {
                continue;
            };
            for processor in checks {
                assert_eq!(processor["host"].as_str(), Some("127.0.0.1:9001"), "{path}");
                processors += 1;
            }
        }
        assert!(processors > 0, "{path} has checks");
    }
}

/// `part` of the model gateway's file with only the check port in each map of ports, which is all
/// an MCP gateway uses.
fn check_port_only(part: &Yaml) -> Yaml {
    let check_port = Yaml::Integer(9000);
    match part {
        Yaml::Hash(entries) => {
            let ports = entries.contains_key(&check_port);
            let kept = entries
                .iter()
                .filter(|(name, _)| !ports || **name == check_port)
                .map(|(name, value)| (name.clone(), check_port_only(value)));
            Yaml::Hash(kept.collect())
        }
        Yaml::Array(items) => Yaml::Array(items.iter().map(check_port_only).collect()),
        other => other.clone(),
    }
}

/// A route's policy without what differs for sign-in: the addresses and the API keys.
fn without_addresses_and_keys(policy: &Yaml) -> Yaml {
    let Yaml::Hash(entries) = policy else {
        return policy.clone();
    };
    let differs = ["issuer", "jwks", "resource", "audiences", "keys"];
    let same = entries
        .iter()
        .filter(|(name, _)| !name.as_str().is_some_and(|name| differs.contains(&name)))
        .map(|(name, value)| (name.clone(), without_addresses_and_keys(value)));
    Yaml::Hash(same.collect())
}
