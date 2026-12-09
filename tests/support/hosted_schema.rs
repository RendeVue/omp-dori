//! Validate every catalog gate, including offered rows, through stock OMP's public settings CLI.
use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::hosted_harness::Hosted;
use crate::policy::{Class, Hiding, Role, STOCK, Tool};
use crate::support::contract::enabled;

/// Every gate with the rows it gates.
fn values() -> BTreeMap<&'static str, (Value, Vec<&'static Tool>)> {
    let mut values: BTreeMap<_, (Value, Vec<_>)> = BTreeMap::new();
    for tool in STOCK {
        match tool.hiding {
            Hiding::Features(settings) => {
                for &(key, value) in settings {
                    let value = Value::from(value);
                    let gate = values
                        .entry(key)
                        .or_insert_with(|| (value.clone(), Vec::new()));
                    assert_eq!(gate.0, value, "inconsistent shared gate {key}");
                    gate.1.push(tool);
                }
            }
            Hiding::LaunchSelection | Hiding::NoSwitch => {}
        }
    }
    values
}

fn validate(host: &Hosted, values: &BTreeMap<&str, (Value, Vec<&Tool>)>) -> Vec<String> {
    let schema: Value = serde_json::from_str(&host.stock(&["config", "list", "--json"])).unwrap();
    let catalog = host.catalog();
    let roles = [Role::Lead, Role::Lane, Role::Subagent, Role::LookOnly];
    let mut invalid = Vec::new();
    for (key, (value, tools)) in values {
        if schema.get(key).is_none() {
            // The gate of an offered public tool newer than the installed stock gates nothing
            // here (`gitlab.enabled` before stock 19.3.0); a gate applied at launch is always known.
            let newer = tools.iter().all(|tool| {
                !catalog.contains(tool.name)
                    && roles.iter().all(|role| tool.class(*role) != Class::Hidden)
            });
            if !newer {
                invalid.push(format!("unknown setting {key}"));
            }
            continue;
        }
        let rendered = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        // `config set` uses the installed schema's type, enum and numeric-range validation.
        // It only changes this disposable profile; no model or hosted process is started here.
        if let Err(error) = host.stock_result(&["config", "set", key, &rendered]) {
            invalid.push(format!("{key}={rendered}: {error}"));
        }
    }
    invalid
}

#[test]
fn every_catalog_gate_value_is_valid_in_stock_omp() {
    if !enabled() {
        return;
    }
    let host = Hosted::new("headless", "");
    assert_eq!(validate(&host, &values()), Vec::<String>::new());
}

#[test]
fn invalid_hidden_gate_value_fails_the_stock_schema_contract() {
    if !enabled() {
        return;
    }
    let host = Hosted::new("headless", "");
    let mut gates = values();
    gates.get_mut("eval.py").expect("production H gate").0 = json!("not-a-boolean");
    let invalid = validate(&host, &gates);
    assert_eq!(invalid.len(), 1, "{invalid:?}");
    assert!(invalid[0].starts_with("eval.py="), "{invalid:?}");
    eprintln!("red invalid H gate value: {}", invalid[0]);
}
