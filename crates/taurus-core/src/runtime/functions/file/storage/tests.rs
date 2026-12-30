use super::*;
use serde_json::json;

fn input(value: serde_json::Value) -> Argument {
    Argument::Eval(from_json_value(value))
}

#[test]
fn file_ids_are_checked_without_rounding_or_trusting_filenames() {
    for value in [
        json!({"id":-1}),
        json!({"id":0}),
        json!({"id":1.5}),
        json!({"id":"5"}),
        json!({"fileName":"bad","value":"hello"}),
        json!({"id":9_007_199_254_740_992_i64}),
        json!(true),
    ] {
        assert!(Inputs(&[input(value)]).id().is_err());
    }
    assert_eq!(
        Inputs(&[input(json!({"id":7,"fileName":"old.txt"}))]).id(),
        Ok(7)
    );
}

#[test]
fn omitted_settings_have_safe_defaults_and_invalid_modes_fail() {
    let empty = Inputs(&[]);
    assert_eq!(empty.conflict(2, Conflict::Fail), Ok(Conflict::Fail));
    assert_eq!(empty.conflict(2, Conflict::Rename), Ok(Conflict::Rename));
    assert_eq!(empty.recursive(), Ok(false));
    assert!(
        Inputs(&[input(json!(null)), input(json!("true"))])
            .recursive()
            .is_err()
    );
    for (mode, expected) in [
        (" Rename ", Conflict::Rename),
        ("REPLACE", Conflict::Replace),
        ("fail", Conflict::Fail),
    ] {
        assert_eq!(
            Inputs(&[input(json!(mode))]).conflict(0, Conflict::Rename),
            Ok(expected)
        );
    }
    assert!(
        Inputs(&[input(json!("invalid"))])
            .conflict(0, Conflict::Fail)
            .is_err()
    );
}

#[test]
fn content_type_is_inferred_from_the_path_unless_overridden() {
    let empty = Inputs(&[]);
    for path in ["/data.json", "/data.JsOn"] {
        assert_eq!(empty.content_type(path).unwrap(), "application/json");
    }
    for path in ["/note", "/data.json.txt"] {
        assert_eq!(
            empty.content_type(path).unwrap(),
            "text/plain; charset=utf-8"
        );
    }
    let args = [
        input(json!("{}")),
        input(json!("/data.json")),
        input(json!("text/custom")),
    ];
    assert_eq!(
        Inputs(&args).content_type("/data.json").unwrap(),
        "text/custom"
    );
}

#[test]
fn renames_cannot_move_a_file_into_another_directory() {
    for name in ["", " ", ".", "..", "a/b", "a\\b"] {
        assert!(Inputs(&[input(json!(name))]).name(0).is_err());
    }
    assert_eq!(
        Inputs(&[input(json!("Résumé.pdf"))]).name(0).unwrap(),
        "Résumé.pdf"
    );
}

#[test]
fn editor_and_runtime_expose_the_same_optional_settings() {
    let module = crate::registry::build_modules()
        .into_iter()
        .find(|m| m.identifier == "taurus-file")
        .unwrap();
    assert_eq!(module.function_definitions.len(), 19);
    let mut optionals = 0;
    for def in &module.function_definitions {
        let runtime = module
            .runtime_function_definitions
            .iter()
            .find(|r| r.runtime_name == def.runtime_name)
            .unwrap();
        assert_eq!(runtime.signature, def.signature);
        assert!(
            crate::handler::registry::FunctionStore::default()
                .get(&def.runtime_name)
                .is_some()
        );
        for p in &def.parameter_definitions {
            let param = runtime
                .runtime_parameter_definitions
                .iter()
                .find(|r| r.runtime_name == p.runtime_name)
                .unwrap();
            let optional = def.signature.contains(&format!("{}?:", p.runtime_name));
            assert_eq!(
                p.optional.unwrap_or(false),
                optional,
                "{}",
                def.runtime_name
            );
            assert_eq!(param.optional, p.optional);
            optionals += usize::from(optional);
        }
    }
    assert_eq!(optionals, 10);
}
