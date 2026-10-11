use super::*;
use serde_json::json;

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => panic!("not an object"),
    }
}

fn round_trip(op: Op) {
    let wire = encode(op.clone());
    assert_eq!(decode_value(&wire).unwrap(), op, "wire: {wire}");
}

#[test]
fn register_encodes_like_fake_agent() {
    // tests/cross-service/fake-agent/main.go connectAndRegister
    let wire = encode(Op::Register {
        services: vec![ServiceRef {
            name: "echo".into(),
            kind: Some(ServiceKind::Http),
        }],
    });
    assert_eq!(
        wire,
        json!({"mcpwarp":{"v":1,"op":"register","services":[{"name":"echo","kind":"http"}]}})
    );
}

#[test]
fn unregister_omits_kind() {
    let wire = encode(Op::Unregister {
        services: vec![ServiceRef {
            name: "echo".into(),
            kind: None,
        }],
    });
    assert_eq!(
        wire,
        json!({"mcpwarp":{"v":1,"op":"unregister","services":[{"name":"echo"}]}})
    );
}

#[test]
fn registered_go_fixture() {
    // registeredEnvelope{registeredBody{V, Op, Services, Errors}} as Go marshals it.
    let raw = r#"{"mcpwarp":{"v":1,"op":"registered","services":[{"name":"echo","id":"srv_01","url":"https://echo-alice.tunnel.mcpwarp.io/mcp","created":true}],"errors":[{"name":"off","code":"SERVER_DISABLED","message":"server is disabled","id":"srv_02"},{"name":"Bad","code":"INVALID_NAME","message":"bad name"}]}}"#;
    let v: Value = serde_json::from_str(raw).unwrap();
    let op = decode(&obj(v.clone())).unwrap();
    assert_eq!(
        op,
        Op::Registered {
            services: vec![RegisteredService {
                name: "echo".into(),
                id: "srv_01".into(),
                url: Some("https://echo-alice.tunnel.mcpwarp.io/mcp".into()),
                created: true,
            }],
            errors: vec![
                ServiceError {
                    name: "off".into(),
                    code: ServiceErrorCode::ServerDisabled,
                    message: "server is disabled".into(),
                    id: Some("srv_02".into()),
                },
                ServiceError {
                    name: "Bad".into(),
                    code: ServiceErrorCode::InvalidName,
                    message: "bad name".into(),
                    id: None,
                },
            ],
        }
    );
    assert_eq!(encode(op), v);
}

#[test]
fn registered_go_fixture_minimal() {
    // url omitempty, created false, errors omitted, services always present.
    let raw = r#"{"mcpwarp":{"v":1,"op":"registered","services":[{"name":"echo","id":"srv_01","created":false}]}}"#;
    let v: Value = serde_json::from_str(raw).unwrap();
    let op = decode_value(&v).unwrap();
    let Op::Registered { services, errors } = &op else {
        panic!("{op:?}")
    };
    assert_eq!(services[0].url, None);
    assert!(!services[0].created);
    assert!(errors.is_empty());
    assert_eq!(encode(op), v);
}

#[test]
fn registered_empty_services() {
    let raw = r#"{"mcpwarp":{"v":1,"op":"registered","services":[],"errors":[{"name":"x","code":"USERNAME_REQUIRED","message":"pick a username"}]}}"#;
    let op = decode_value(&serde_json::from_str(raw).unwrap()).unwrap();
    assert!(matches!(
        op,
        Op::Registered { services, errors } if services.is_empty()
            && errors[0].code == ServiceErrorCode::UsernameRequired
    ));
}

#[test]
fn unregistered_go_fixture() {
    let raw =
        r#"{"mcpwarp":{"v":1,"op":"unregistered","services":[{"name":"echo","id":"srv_01"}]}}"#;
    let v: Value = serde_json::from_str(raw).unwrap();
    let op = decode_value(&v).unwrap();
    assert_eq!(
        op,
        Op::Unregistered {
            services: vec![UnregisteredService {
                name: "echo".into(),
                id: "srv_01".into()
            }]
        }
    );
    assert_eq!(encode(op), v);
}

#[test]
fn disable_go_fixture() {
    // DisableServer: disableBody{Op: "disable", ID, Reason: "disabled"}
    let raw = r#"{"mcpwarp":{"v":1,"op":"disable","id":"srv_01","reason":"disabled"}}"#;
    let v: Value = serde_json::from_str(raw).unwrap();
    let op = decode_value(&v).unwrap();
    assert_eq!(
        op,
        Op::Disable {
            id: "srv_01".into(),
            reason: "disabled".into()
        }
    );
    assert_eq!(encode(op), v);
}

#[test]
fn enable_go_fixture() {
    let raw = r#"{"mcpwarp":{"v":1,"op":"enable","id":"srv_01","name":"echo"}}"#;
    let v: Value = serde_json::from_str(raw).unwrap();
    let op = decode_value(&v).unwrap();
    assert_eq!(
        op,
        Op::Enable {
            id: "srv_01".into(),
            name: "echo".into()
        }
    );
    assert_eq!(encode(op), v);
}

#[test]
fn error_go_fixtures() {
    for (code, want) in [
        ("BAD_REQUEST", MessageErrorCode::BadRequest),
        ("UNSUPPORTED_VERSION", MessageErrorCode::UnsupportedVersion),
        ("UNKNOWN_OP", MessageErrorCode::UnknownOp),
        ("TOO_MANY_SERVICES", MessageErrorCode::TooManyServices),
        ("OVERLOADED", MessageErrorCode::Overloaded),
        ("CONNECTION_LIMIT", MessageErrorCode::ConnectionLimit),
    ] {
        let v = json!({"mcpwarp":{"v":1,"op":"error","code":code,"message":"m"}});
        let op = decode_value(&v).unwrap();
        assert_eq!(
            op,
            Op::Error {
                code: want,
                message: "m".into()
            }
        );
        assert_eq!(encode(op), v);
    }
}

#[test]
fn service_error_codes() {
    for (code, want) in [
        ("INVALID_NAME", ServiceErrorCode::InvalidName),
        ("USERNAME_REQUIRED", ServiceErrorCode::UsernameRequired),
        ("SERVER_DISABLED", ServiceErrorCode::ServerDisabled),
        ("QUOTA_EXCEEDED", ServiceErrorCode::QuotaExceeded),
        ("CONFLICT", ServiceErrorCode::Conflict),
        ("INTERNAL", ServiceErrorCode::Internal),
        (
            "SOMETHING_NEW",
            ServiceErrorCode::Other("SOMETHING_NEW".into()),
        ),
    ] {
        let got: ServiceErrorCode = serde_json::from_value(json!(code)).unwrap();
        assert_eq!(got, want);
        assert_eq!(serde_json::to_value(&got).unwrap(), json!(code));
        assert_eq!(got.to_string(), code);
    }
}

#[test]
fn unknown_values_fall_back() {
    let v = json!({"mcpwarp":{"v":1,"op":"error","code":"NEW_THING","message":"x"}});
    let op = decode_value(&v).unwrap();
    assert_eq!(
        op,
        Op::Error {
            code: MessageErrorCode::Other("NEW_THING".into()),
            message: "x".into()
        }
    );
    assert_eq!(encode(op), v);
    let v = json!({"mcpwarp":{"v":1,"op":"registered","services":[],
        "errors":[{"name":"a","code":"NO_RESPONDERS","message":"m"}]}});
    let op = decode_value(&v).unwrap();
    let Op::Registered { errors, .. } = &op else {
        panic!()
    };
    assert_eq!(
        errors[0].code,
        ServiceErrorCode::Other("NO_RESPONDERS".into())
    );
    assert_eq!(encode(op), v);
    let v = json!({"mcpwarp":{"v":1,"op":"teleport","whatever":1}});
    assert_eq!(decode_value(&v).unwrap(), Op::Unknown);
    let k: ServiceKind = serde_json::from_value(json!("docker")).unwrap();
    assert_eq!(k, ServiceKind::Unknown);
}

#[test]
fn decode_rejects() {
    assert!(matches!(
        decode_value(&json!({"other": 1})),
        Err(DecodeError::NotMcpwarp)
    ));
    assert!(matches!(
        decode_value(&json!([1])),
        Err(DecodeError::NotMcpwarp)
    ));
    assert!(matches!(
        decode_value(&json!({"mcpwarp":{"v":2,"op":"registered"}})),
        Err(DecodeError::UnsupportedVersion(2))
    ));
    assert!(matches!(
        decode_value(&json!({"mcpwarp":{"op":"registered"}})),
        Err(DecodeError::Malformed(_))
    ));
    assert!(matches!(
        decode_value(&json!({"mcpwarp":{"v":1,"op":"disable"}})),
        Err(DecodeError::Malformed(_))
    ));
}

#[test]
fn all_ops_round_trip() {
    round_trip(Op::Register {
        services: vec![
            ServiceRef {
                name: "a".into(),
                kind: Some(ServiceKind::Stdio),
            },
            ServiceRef {
                name: "b".into(),
                kind: Some(ServiceKind::Http),
            },
        ],
    });
    round_trip(Op::Unregister {
        services: vec![ServiceRef {
            name: "a".into(),
            kind: None,
        }],
    });
    round_trip(Op::Registered {
        services: vec![],
        errors: vec![],
    });
    round_trip(Op::Unregistered { services: vec![] });
    round_trip(Op::Disable {
        id: "i".into(),
        reason: "r".into(),
    });
    round_trip(Op::Enable {
        id: "i".into(),
        name: "n".into(),
    });
    round_trip(Op::Error {
        code: MessageErrorCode::Overloaded,
        message: "slow down".into(),
    });
}

#[test]
fn register_batches_split_at_100() {
    let services: Vec<ServiceRef> = (0..250)
        .map(|i| ServiceRef {
            name: format!("s{i}"),
            kind: Some(ServiceKind::Http),
        })
        .collect();
    let batches = register_batches(&services);
    let sizes: Vec<usize> = batches
        .iter()
        .map(|b| b["mcpwarp"]["services"].as_array().unwrap().len())
        .collect();
    assert_eq!(sizes, vec![100, 100, 50]);
    assert!(register_batches(&[]).is_empty());
}

#[test]
fn names() {
    for ok in ["a", "0", "ab", "a-b", "a--b", "abc123", &"a".repeat(30)] {
        assert_eq!(validate_name(ok), Ok(()), "{ok}");
    }
    assert_eq!(validate_name(""), Err(NameError::Empty));
    assert_eq!(validate_name(&"a".repeat(31)), Err(NameError::TooLong));
    assert_eq!(validate_name("-a"), Err(NameError::EdgeHyphen));
    assert_eq!(validate_name("a-"), Err(NameError::EdgeHyphen));
    assert_eq!(validate_name("-"), Err(NameError::EdgeHyphen));
    for bad in ["A", "a_b", "a.b", "a b", "é"] {
        assert_eq!(validate_name(bad), Err(NameError::InvalidChar), "{bad}");
    }
}
