//! The MCP demo of `examples/mcp`.

use yaml_rust2::{Yaml, YamlLoader};

use crate::repository;

/// The demo's gateway file has its own servers, sign-in addresses and key. The rest is the example
/// for a real deployment, so what the demo shows also holds there.
#[test]
fn the_demo_gateway_works_like_the_example() {
    let read = |path: &str| {
        let text = std::fs::read_to_string(repository().join(path)).expect(path);
        YamlLoader::load_from_str(&text).expect("YAML").remove(0)
    };
    let demo = read("examples/mcp/gateway.yaml");
    let example = read("examples/agentgateway/mcp.yaml");
    for part in ["config", "frontendPolicies", "gateways"] {
        assert!(!example[part].is_badvalue(), "{part}");
        assert_eq!(demo[part], example[part], "{part}");
    }
    let routes = |file: &Yaml| file["routes"].as_vec().expect("routes").clone();
    let (demo, example) = (routes(&demo), routes(&example));
    assert_eq!(demo.len(), example.len());
    for (demo, example) in demo.iter().zip(&example) {
        let name = example["name"].as_str().expect("a name");
        assert_eq!(demo["name"], example["name"]);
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
