//! Mojentic 4.0.2's recovery construction contract, verified against the published crate.
//! The cases and verifier originate in Mojentic at 2748baf0ec33edc434c6ac6e55c837524181f12c.
//! Copyright (c) 2024-2025 Stacey Vetzal, under the MIT License in the repository root.
use mojentic::{
    error::MojenticError,
    llm::recovery::{
        Category, CompletionDecodeError, Failure, Operation, Outcome, Provider, RecoveryError,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io;

fn provider(name: &str) -> Provider {
    match name {
        "ollama" => Provider::Ollama,
        "omlx" => Provider::Omlx,
        "open_ai" => Provider::OpenAi,
        other => panic!("unknown provider {other}"),
    }
}

fn operation(name: &str) -> Operation {
    match name {
        "ordinary" => Operation::Ordinary,
        "structured" => Operation::Structured,
        "streaming" => Operation::Streaming,
        other => panic!("unknown operation {other}"),
    }
}

fn category(name: &str) -> Category {
    match name {
        "transport" => Category::Transport,
        "http" => Category::Http,
        "protocol" => Category::Protocol,
        other => panic!("unknown category {other}"),
    }
}

fn build(case: &Value, private: &str) -> Failure {
    let text = |key: &str| case[key].as_str().expect("case text");
    let failure = Failure::new(
        provider(text("provider")),
        operation(text("operation")),
        category(text("category")),
    );
    let private = || io::Error::other(private.to_owned());
    match text("cause") {
        "none" => failure,
        "output_limit" => failure.with_cause(CompletionDecodeError::Length),
        "io_error_with_output_limit" => {
            failure.with_cause(io::Error::other(CompletionDecodeError::Length))
        }
        "io_error_with_private_text" => failure.with_cause(private()),
        "private_text_then_output_limit" => failure
            .with_cause(private())
            .with_cause(CompletionDecodeError::Length),
        other => panic!("unknown cause {other}"),
    }
}

#[test]
fn a_caller_builds_each_contract_case_and_reads_back_its_typed_cause() {
    let contract_bytes = include_bytes!("contracts/recovery_error_construction_v1.json");
    let digest: [u8; 32] = Sha256::digest(contract_bytes).into();
    assert_eq!(
        digest,
        [
            0x55, 0xf3, 0x3e, 0xa3, 0xdf, 0x9d, 0x84, 0xee, 0x38, 0x77, 0x2c, 0xd9, 0xa5, 0x0c,
            0x0e, 0x04, 0x9b, 0xa5, 0xb8, 0x17, 0xaf, 0xe0, 0xa8, 0xb8, 0xf0, 0x0a, 0x83, 0x03,
            0xb4, 0x42, 0x72, 0xf2,
        ]
    );
    let contract: Value = serde_json::from_slice(contract_bytes).expect("contract");
    assert_eq!(contract["version"], "recovery-error-construction-v1");
    let private = contract["private_text"].as_str().expect("private text");
    let cases = contract["cases"].as_array().expect("cases");
    assert_eq!(
        cases
            .iter()
            .map(|case| case["name"].as_str().expect("name"))
            .collect::<Vec<_>>(),
        [
            "without_cause",
            "direct_typed_cause",
            "typed_cause_inside_io_error",
            "private_text_cause",
            "last_cause_wins",
        ]
    );

    for case in cases {
        let name = &case["name"];
        let failure = build(case, private);
        assert!(failure.inspect_response_bytes().is_empty(), "{name}");
        assert!(failure.inspect_response_headers().is_none(), "{name}");
        assert!(!format!("{failure:?}").contains(private), "{name}");

        let cause = failure.inspect_cause();
        match case["cause"].as_str().expect("cause") {
            "none" => assert!(cause.is_none(), "{name}"),
            "output_limit" | "private_text_then_output_limit" => assert_eq!(
                cause.and_then(|cause| cause.downcast_ref::<CompletionDecodeError>()),
                Some(&CompletionDecodeError::Length),
                "{name}"
            ),
            "io_error_with_output_limit" => {
                let wrapper = cause.and_then(|cause| cause.downcast_ref::<io::Error>());
                assert_eq!(
                    wrapper
                        .and_then(io::Error::get_ref)
                        .and_then(|inner| inner.downcast_ref::<CompletionDecodeError>()),
                    Some(&CompletionDecodeError::Length),
                    "{name}"
                );
            }
            "io_error_with_private_text" => {
                let cause = cause
                    .and_then(|cause| cause.downcast_ref::<io::Error>())
                    .expect("the private cause retains its I/O error type");
                assert_eq!(cause.to_string(), private, "{name}");
            }
            other => panic!("unknown cause {other}"),
        }

        let mut expected = contract["new_failure"].clone();
        for key in ["provider", "operation", "category"] {
            expected[key] = case[key].clone();
        }
        assert_eq!(
            serde_json::to_value(&failure).expect("json"),
            expected,
            "{name}"
        );

        let error = MojenticError::Recovery(Box::new(RecoveryError {
            stream_metrics: None,
            outcome: Outcome::Interrupted,
            failure: Box::new(failure.clone()),
            history: vec![failure],
        }));
        let MojenticError::Recovery(recovery) = &error else {
            unreachable!()
        };
        let safe = [
            format!("{error:?}"),
            error.to_string(),
            serde_json::to_string(recovery).expect("json"),
        ];
        for output in safe {
            assert!(!output.contains(private), "{name}: {output}");
        }
        assert_eq!(
            serde_json::to_value(recovery).expect("json"),
            json!({"outcome": "interrupted", "failure": expected, "history": [expected]}),
            "{name}"
        );
    }
}
