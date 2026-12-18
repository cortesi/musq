//! Tests for tagged SQLite values.
#![cfg(feature = "json")]

#[cfg(test)]
mod tests {

    use musq::{
        Text, Value,
        json::{decode, encode},
    };
    use serde_json::json;

    #[test]
    fn tagged_values_round_trip() {
        let values = [
            Value::Null { type_info: None },
            Value::Integer {
                value: i64::MIN,
                type_info: None,
            },
            Value::Integer {
                value: i64::MAX,
                type_info: None,
            },
            Value::Text {
                value: Text::from(""),
                type_info: None,
            },
            Value::Text {
                value: Text::from("beef"),
                type_info: None,
            },
            Value::Blob {
                value: vec![0xbe, 0xef].into(),
                type_info: None,
            },
            Value::Double {
                value: f64::INFINITY,
                type_info: None,
            },
            Value::Double {
                value: f64::NEG_INFINITY,
                type_info: None,
            },
            Value::Double {
                value: -0.0,
                type_info: None,
            },
            Value::Double {
                value: 0.12345678901234567,
                type_info: None,
            },
        ];
        for value in values {
            let encoded = encode(&value).unwrap();
            let wire = serde_json::to_string(&encoded).unwrap();
            let decoded = decode(&serde_json::from_str(&wire).unwrap()).unwrap();
            if let (Value::Double { value: a, .. }, Value::Double { value: b, .. }) =
                (&value, &decoded)
            {
                assert_eq!(a.to_bits(), b.to_bits());
            }
            assert_eq!(encode(&decoded).unwrap(), encoded);
        }
    }

    #[test]
    fn invalid_tags_and_payloads_are_rejected() {
        for value in [
            json!(null),
            json!({"type":"unknown"}),
            json!({"type":"null","value":null}),
            json!({"type":"integer","value":"9223372036854775808"}),
            json!({"type":"integer","value":1}),
            json!({"type":"blob","value":"!"}),
            json!({"type":"real","value":"NaN"}),
            json!({"type":"text","value":1}),
        ] {
            assert!(decode(&value).is_err());
        }
        assert!(
            encode(&Value::Double {
                value: f64::NAN,
                type_info: None
            })
            .is_err()
        );
    }
}
