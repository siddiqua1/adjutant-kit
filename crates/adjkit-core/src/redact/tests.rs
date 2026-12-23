use std::path::Path;

use serde_json::{Value, json};

use super::{PrivacyViolation, REDACTED_PLACEHOLDER, RedactionPolicy};

/// Checks each `(input, expected)` pair, and that the result is final and passes the scan.
fn assert_redacts(policy: &RedactionPolicy, cases: &[(&str, &str)]) {
    for (input, expected) in cases {
        let redacted = policy.redact_text(input);
        assert_eq!(redacted, *expected, "redacting {input:?}");
        assert_eq!(policy.redact_text(&redacted), redacted, "again {input:?}");
        let scan = |text: &str| policy.scan_log_for_violations("entry", text.as_bytes());
        assert_eq!(scan(&redacted), Ok(()), "{input:?} became {redacted:?}");
        assert_eq!(
            scan(input).is_err(),
            input != expected,
            "the scan should reject what redaction changes: {input:?}"
        );
    }
}

#[test]
fn headers_are_removed_to_the_end_of_their_line() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            (
                "Authorization: Bearer secret_123\nstatus=ok",
                "[REDACTED_HEADER]\nstatus=ok",
            ),
            (
                "Proxy: 1\r\nset-cookie: sid=secret_123; Path=/\r\nnext",
                "Proxy: 1\r\n[REDACTED_HEADER]\r\nnext",
            ),
            ("cookie: theme=dark", "[REDACTED_HEADER]"),
            ("Proxy-Authorization: Basic eA==", "Proxy-[REDACTED_HEADER]"),
            // Inside quotes the header ends with them, so the rest of the line survives.
            (
                r#"headers=["Authorization: Digest a=\"b\", c", "Host: x"] status=401"#,
                r#"headers=["[REDACTED_HEADER]", "Host: x"] status=401"#,
            ),
        ],
    );
}

#[test]
fn bearer_tokens_are_removed_without_eating_what_follows() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            (
                "prefix bearer secret_123 suffix",
                "prefix [REDACTED_BEARER] suffix",
            ),
            ("Bearer\tabc\tnext", "[REDACTED_BEARER]\tnext"),
            (
                r#"("x", "Bearer abc", 5)"#,
                r#"("x", "[REDACTED_BEARER]", 5)"#,
            ),
            (r#"bearer "a b" next"#, "[REDACTED_BEARER] next"),
            ("Bearer ", "[REDACTED]"),
        ],
    );
}

#[test]
fn url_queries_and_forms_lose_only_their_secrets() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            (
                "GET /search?token=s1&access_token=s2&api_key=s3&apikey=s4&session_id=s5&page=2 HTTP/1.1",
                "GET /search?token=[REDACTED]&access_token=[REDACTED]&api_key=[REDACTED]&apikey=[REDACTED]&session_id=[REDACTED]&page=2 HTTP/1.1",
            ),
            (
                "PASSWORD=abc123&user=acct_alpha",
                "PASSWORD=[REDACTED]&user=acct_alpha",
            ),
            ("mytoken=plain&user=a", "mytoken=[REDACTED]&user=a"),
            ("user[token]=abc&x=1", "user[token]=[REDACTED]&x=1"),
            ("token=&page=2", "token=&page=2"),
        ],
    );
}

#[test]
fn urls_lose_their_user_and_password() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            (
                "proxy http://ada:pa@ss@proxy.test:8080/x?mail=a@b.test failed",
                "proxy http://[REDACTED]@proxy.test:8080/x?mail=a@b.test failed",
            ),
            (
                "https://example.test/@handle and a@b.test",
                "https://example.test/@handle and a@b.test",
            ),
            // Characters that should have been encoded.
            (
                "http://ada:p#s/s?@proxy.test:8080/x failed",
                "http://[REDACTED]@proxy.test:8080/x failed",
            ),
            (
                "http://localhost:8080/x?mail=a@b.test",
                "http://localhost:8080/x?mail=a@b.test",
            ),
        ],
    );
}

#[test]
fn log_fields_and_debug_output_lose_only_their_secrets() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            (
                "saved token=abc user=acct_alpha",
                "saved token=[REDACTED] user=acct_alpha",
            ),
            (
                r#"Config { user: "a", token: Some("x y"), port: 1 }"#,
                r#"Config { user: "a", token: [REDACTED], port: 1 }"#,
            ),
            (
                r#"tokens: ["a, b", "c"], port: 1"#,
                "tokens: [REDACTED], port: 1",
            ),
            (
                "span{token=abc}: sample_app::auth: ready",
                "span{token=[REDACTED]}: sample_app::auth: ready",
            ),
            (
                r#"body=b"x", secret=b"a b" n=1"#,
                r#"body=b"x", secret=[REDACTED] n=1"#,
            ),
            (
                r#"{"token" : "a\"b", "n": 1}"#,
                r#"{"token" : "[REDACTED]", "n": 1}"#,
            ),
            (
                r#"sent "{\"token\":\"a\\\"b\",\"n\":1}" ok"#,
                r#"sent "{\"token\":\"[REDACTED]\",\"n\":1}" ok"#,
            ),
            // Values that can contain spaces are private to the end of the line.
            ("password: correct horse battery", "password: [REDACTED]"),
            ("password: none of them", "password: [REDACTED]"),
            ("cookie=a=1&2; b=3", "cookie=[REDACTED]"),
            ("auth=Basic dXNlcg== user=a", "auth=[REDACTED] user=a"),
            // Badly quoted values must not leak their tail.
            ("token='O'Brien' x=1", "token='[REDACTED]' x=1"),
            (r#"token="never closed"#, r#"token="[REDACTED]"#),
            (r#"token="""a b""" x=1"#, r#"token="""[REDACTED]""" x=1"#),
            (
                "token = '''\na\nb\n'''\nx = 1",
                "token = '''[REDACTED]'''\nx = 1",
            ),
            (r#"token="""never closed"#, r#"token="[REDACTED]"#),
        ],
    );
    // The header name itself is denied as well.
    assert_eq!(
        RedactionPolicy::standard().redact_text("authorization=Basic dXNlcg=="),
        "[REDACTED]=[REDACTED]"
    );
}

#[test]
fn a_value_may_be_on_the_next_line() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            ("Password:\nhunter2\nok", "Password:\n[REDACTED]\nok"),
            (
                "token: \r\n\r\n  YWJj==\r\n",
                "token: \r\n\r\n  [REDACTED]\r\n",
            ),
            // The next field, a sentence, and the end of an object are not values.
            ("token:\nuser=ada", "token:\nuser=ada"),
            ("no token:\nstarted in 5 ms", "no token:\nstarted in 5 ms"),
            ("{ token:\n}", "{ token:\n}"),
        ],
    );
}

#[test]
fn several_words_can_be_one_value() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            ("secret: correct horse", "secret: [REDACTED]"),
            (
                "client_secret=abc user=ada",
                "client_secret=[REDACTED] user=ada",
            ),
            ("db.password=12345678", "db.password=[REDACTED]"),
            ("config.token:12", "config.token:[REDACTED]"),
            ("pwd=abc user=ada", "pwd=[REDACTED]"),
        ],
    );
}

#[test]
fn a_label_marks_the_value_next_to_it() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            (
                r#"headers=[("x-api-key", "abc"), ("accept", "text/html")]"#,
                r#"headers=[("x-api-key", "[REDACTED]"), ("accept", "text/html")]"#,
            ),
            (
                r#"["--port", "1", "--token", "abc", "--quiet"]"#,
                r#"["--port", "1", "--token", "[REDACTED]", "--quiet"]"#,
            ),
            (
                "sample-app --token abc --port 1",
                "sample-app --token [REDACTED] --port 1",
            ),
            (
                r#"Field { name: "token", kind: Text, value: "abc" }, Field { value: "b" }"#,
                r#"Field { name: "token", kind: Text, value: "[REDACTED]" }, Field { value: "b" }"#,
            ),
            (
                "env:\n  - name: API_TOKEN\n    value: abc\n  - name: PORT\n    value: 1",
                "env:\n  - name: API_TOKEN\n    value: [REDACTED]\n  - name: PORT\n    value: 1",
            ),
            (
                r#"<input name="csrf" value="abc"><input name="page" value="2">"#,
                r#"<input name="csrf" value="[REDACTED]"><input name="page" value="2">"#,
            ),
            (
                "<user>ada</user><password hint='x'>abc</password>",
                "<user>ada</user><password hint='x'>[REDACTED]</password>",
            ),
            // These only talk about names.
            (
                r#"["token", "user", "page"]"#,
                r#"["token", "user", "page"]"#,
            ),
            ("--token --port 1", "--token --port 1"),
            ("fn f() -> Option<Token>", "fn f() -> Option<Token>"),
            ("<token/> and </token>", "<token/> and </token>"),
        ],
    );
}

#[test]
fn private_fields_of_a_form_are_removed() {
    let form = |password: &str| {
        let lines = [
            "--x",
            r#"Content-Disposition: form-data; name="user""#,
            "",
            "ada",
            "--x",
            r#"Content-Disposition: form-data; filename="a"; name="password""#,
            "Content-Type: text/plain",
            "",
            password,
            "--x--",
        ];
        lines.join("\r\n")
    };
    let (raw, clean) = (form("correct\r\nhorse"), form(REDACTED_PLACEHOLDER));
    // `Debug` output shows the same with escaped line breaks.
    let (raw_debug, clean_debug) = (format!("{raw:?}"), format!("{clean:?}"));
    assert_redacts(
        &RedactionPolicy::standard(),
        &[(&raw, &clean), (&raw_debug, &clean_debug)],
    );
}

#[test]
fn encoding_does_not_hide_anything() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            (
                "GET /login?next=%2Fa%3Ftoken%3Dabc&page=2",
                "GET /login?next=[REDACTED]&page=2",
            ),
            // A link in a link in a link.
            ("next=a%25253Ftoken%25253Dabc x", "next=[REDACTED] x"),
            ("access%5Ftoken=abc&x=1", "access%5Ftoken=[REDACTED]&x=1"),
            ("file:///C%3A/Users/ada/x y", "[REDACTED] y"),
            (
                "q=100%25%20sure&page=2 50% off",
                "q=100%25%20sure&page=2 50% off",
            ),
        ],
    );
}

#[test]
fn escaped_line_breaks_do_not_hide_what_follows() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            (
                r#"body="a\nauth=abc user=ada""#,
                r#"body="a\nauth=[REDACTED] user=ada""#,
            ),
            // A backslash can be part of the value, so everything after it goes as well.
            (r#"body="auth=ab\nc""#, r#"body="auth=[REDACTED]""#),
            (
                r#"output="in:\n/home/ada/x\n""#,
                r#"output="in:\n<HOME>/x\n""#,
            ),
        ],
    );
}

#[test]
fn harmless_text_stays_readable() {
    let policy = RedactionPolicy::for_current_user();
    for text in [
        "",
        "token: None, password=null, secret: \"\", has_token=true",
        "sample_app::token: started in 5 ms",
        "error at src/token.rs:12:5",
        "cache_is_authoritative=1 author=ada session_idle_secs=30",
        "GET /home/index 200",
        "/users/42/profile and /srv/home/files/x",
        "ratio 12:30:45 == 1",
        "日本語のログ: 値=1",
        "no secrets here",
    ] {
        assert_eq!(policy.redact_text(text), text);
        policy
            .scan_for_violations("entry", text.as_bytes())
            .unwrap_or_else(|violation| panic!("{text:?}: {violation}"));
    }
}

#[test]
fn home_folders_are_hidden_in_every_spelling() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            (
                "path /home/acct-alpha/app/config.json done",
                "path <HOME>/app/config.json done",
            ),
            ("/Users/acct-alpha/Library/x", "<HOME>/Library/x"),
            (r"C:\Users\acct-alpha\AppData\x", r"<HOME>\AppData\x"),
            ("opens C:/Users/acct-alpha/x", "opens <HOME>/x"),
            (r"c:\users\acct-alpha", "<HOME>"),
            // `Debug` output and JSON double every backslash.
            (r#"path="C:\\Users\\acct-alpha\\x""#, r#"path="<HOME>\\x""#),
            (r"\\?\C:\Users\acct-alpha\x", r"\\?\<HOME>\x"),
            (r"D:\Users\Ada van Dyk\x and C:\b", r"<HOME>\x and C:\b"),
            (
                r"C:\Users\acct-alpha is missing \\server\x",
                r"<HOME> is missing \\server\x",
            ),
            ("/mnt/c/Users/acct-alpha/x", "<HOME>/x"),
            ("cd /c/Users/acct-alpha", "cd <HOME>"),
            ("file:///home/acct-alpha/x", "file://<HOME>/x"),
            ("/mnt/c/users/acct-alpha/x", "<HOME>/x"),
            (r"\\server\users\acct-alpha\x", r"<HOME>\x"),
            (r"\\server\data\Profiles\acct-alpha", "<HOME>"),
            (r"in \\wsl$\Sample\home\acct-alpha\x", r"in <HOME>\x"),
            (
                r#"path="\\\\server\\users\\acct-alpha\\x""#,
                r#"path="<HOME>\\x""#,
            ),
            (r"D:\\data\\users\\x", r"D:\\data\\users\\x"),
            (r"\\server\data\x", r"\\server\data\x"),
        ],
    );
    let disabled = RedactionPolicy::standard().with_redact_home_paths(false);
    assert_redacts(&disabled, &[("/home/acct-alpha/x", "/home/acct-alpha/x")]);
}

#[test]
fn a_configured_home_folder_is_hidden_wherever_it_is() {
    let policy = RedactionPolicy::standard()
        .with_home_dir(Path::new(r"D:\Profiles\Ada"))
        .with_home_dir(Path::new("/var/home/ada"))
        .with_home_dir(Path::new(r"\\server\staff\ada"))
        .with_home_dir(Path::new("/"))
        .with_home_dir(Path::new(r"C:\"));
    assert_redacts(
        &policy,
        &[
            (r"in d:\\profiles\\ada\\x", r"in <HOME>\\x"),
            ("D:/Profiles/Ada", "<HOME>"),
            ("cwd=/var/home/ada", "cwd=<HOME>"),
            ("/var/home/adam/x", "/var/home/adam/x"),
            (r"\\SERVER\Staff\Ada\x", r"<HOME>\x"),
            ("/usr/bin", "/usr/bin"),
            (r"C:\Windows", r"C:\Windows"),
        ],
    );
}

#[test]
fn private_key_blocks_are_removed_whole() {
    assert_redacts(
        &RedactionPolicy::standard(),
        &[
            (
                "a\n-----BEGIN EC PRIVATE KEY-----\nMHcC\nAQEE\n-----END EC PRIVATE KEY-----\nb",
                "a\n[REDACTED]\nb",
            ),
            ("-----BEGIN PRIVATE KEY-----\nMHcC", "[REDACTED]"),
            (
                "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
                "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
            ),
        ],
    );
}

#[test]
fn applications_can_add_their_own_rules() {
    let policy = RedactionPolicy::standard()
        .with_extra_secret_literal("sample-jwt")
        .with_extra_secret_literal("sample-jwt-abc")
        .with_extra_secret_literal("")
        .with_deny_substring("X-Custom-Auth")
        .with_deny_substring("")
        .with_deny_key_part("voucher")
        .with_deny_key_word("pin")
        .with_allowed_key("token_count");
    assert_redacts(
        &policy,
        &[
            (
                "seen sample-jwt-abc and sample-jwt",
                "seen [REDACTED] and [REDACTED]",
            ),
            ("x-custom-auth value", "[REDACTED] value"),
            ("authorization without colon", "[REDACTED] without colon"),
            (
                "giftVoucher=1 userPin=2 pinned=3 token_count=4",
                "giftVoucher=[REDACTED] userPin=[REDACTED] pinned=3 token_count=4",
            ),
        ],
    );
    // Secrets that are part of a placeholder must neither loop nor fail every scan.
    let policy = RedactionPolicy::standard()
        .with_extra_secret_literal("RED")
        .with_deny_substring("home");
    assert_redacts(
        &policy,
        &[(
            "RED at /home/acct-alpha/x token=RED",
            "[REDACTED] at <HOME>/x token=[REDACTED]",
        )],
    );

    let mut value = json!({"id": 42, "seen": ["sample-jwt"]});
    RedactionPolicy::standard()
        .with_extra_secret_literal("42")
        .redact_json_value(&mut value);
    assert_eq!(value, json!({"id": "[REDACTED]", "seen": ["sample-jwt"]}));
}

#[test]
fn debug_output_does_not_reveal_configured_secrets() {
    let policy = RedactionPolicy::standard()
        .with_extra_secret_literal("sample-jwt-abc")
        .with_home_dir(Path::new("/var/home/ada"));
    let shown = format!("{policy:?}");
    assert!(shown.contains("secret_literals: 1"), "{shown}");
    assert!(!shown.contains("sample-jwt") && !shown.contains("ada"));
}

fn sample_document() -> Value {
    json!({
        "user": "acct_alpha",
        "password": "secret_123",
        "has_token": true,
        "nested": { "apiKey": 123, "note": "Bearer abc", "token": null },
        "items": [{ "session_id": ["a"] }, "path /home/acct-alpha/x"],
        "/home/acct-alpha/x": 1,
    })
}

#[test]
fn lenient_json_keeps_private_fields_with_a_placeholder() {
    let policy = RedactionPolicy::standard().with_strict_json_keys(false);
    let mut value = sample_document();
    policy.redact_json_value(&mut value);
    assert_eq!(
        value,
        json!({
            "user": "acct_alpha",
            "password": REDACTED_PLACEHOLDER,
            "has_token": true,
            "nested": {
                "apiKey": REDACTED_PLACEHOLDER,
                "note": "[REDACTED_BEARER]",
                "token": null,
            },
            "items": [{ "session_id": REDACTED_PLACEHOLDER }, "path <HOME>/x"],
            "<HOME>/x": 1,
        })
    );
    let bytes = serde_json::to_vec(&value).expect("serialize");
    assert_eq!(policy.scan_for_violations("data.json", &bytes), Ok(()));
}

#[test]
fn strict_json_drops_private_fields() {
    let policy = RedactionPolicy::standard();
    let mut value = sample_document();
    policy.redact_json_value(&mut value);
    assert_eq!(
        value,
        json!({
            "user": "acct_alpha",
            "nested": { "note": "[REDACTED_BEARER]" },
            "items": [{}, "path <HOME>/x"],
            "<HOME>/x": 1,
        })
    );
    let bytes = serde_json::to_vec(&value).expect("serialize");
    assert_eq!(policy.scan_for_violations("data.json", &bytes), Ok(()));
}

#[test]
fn json_can_name_a_value_in_the_item_next_to_it() {
    let policy = RedactionPolicy::standard();
    // As text, so that a value can come before its name.
    let document = concat!(
        r#"{"headers":[["x-api-key","abc"],["accept","text/html"],["token",null]],"#,
        r#""fields":[{"value":"abc","name":"csrf"},{"name":"page","value":2},"#,
        r#"{"key":"token","value":[1,2],"kind":"text"}],"#,
        r#""args":["sample-app","--token","abc","--password","--port","1"],"#,
        r#""names":["token","user","page"]}"#,
    );
    let expected = concat!(
        r#"{"headers":[["x-api-key","[REDACTED]"],["accept","text/html"],["token",null]],"#,
        r#""fields":[{"value":"[REDACTED]","name":"csrf"},{"name":"page","value":2},"#,
        r#"{"key":"token","value":"[REDACTED]","kind":"text"}],"#,
        r#""args":["sample-app","--token","[REDACTED]","--password","--port","1"],"#,
        r#""names":["token","user","page"]}"#,
    );
    assert_eq!(policy.redact_json_text(document).as_deref(), Some(expected));

    let parse = |text: &str| serde_json::from_str::<Value>(text).expect("JSON");
    let mut value = parse(document);
    policy.redact_json_value(&mut value);
    assert_eq!(value, parse(expected));

    let scan = |text: &str| policy.scan_for_violations("data.json", text.as_bytes());
    assert_eq!(scan(expected), Ok(()));
    for text in [
        r#"["x-api-key","abc"]"#,
        r#"{"value":"abc","name":"csrf"}"#,
        r#"["a","--token","abc"]"#,
    ] {
        let violation = scan(text).expect_err("must be rejected");
        assert!(violation.reason.contains("name marks it"), "{violation}");
    }
}

#[test]
fn json_logs_keep_their_field_order_and_formatting() {
    let policy = RedactionPolicy::standard();
    let log = concat!(
        r#"{"timestamp":"2026-12-15T14:04:05Z","level":"INFO","fields":{"message":"see token:","token":"a","path":"C:\\Users\\acct-alpha\\x","ratio":1.5,"n":-3,"list":[1,"b",[],{}],"none":null},"span":{"authorization":"Basic eA=="}}"#,
        "\r\n",
        "plain text with token=abc\n",
        "\n",
        r#"  {"broken": "token=abc""#,
    );
    let expected = concat!(
        r#"{"timestamp":"2026-12-15T14:04:05Z","level":"INFO","fields":{"message":"see token:","token":"[REDACTED]","path":"<HOME>\\x","ratio":1.5,"n":-3,"list":[1,"b",[],{}],"none":null},"span":{"[REDACTED]":"[REDACTED]"}}"#,
        "\r\n",
        "plain text with token=[REDACTED]\n",
        "\n",
        r#"  {"broken": "token=[REDACTED]""#,
    );
    assert!(
        policy
            .scan_log_for_violations("log", log.as_bytes())
            .is_err()
    );
    assert_eq!(policy.redact_log(log), expected);
    assert_eq!(policy.redact_log(expected), expected);
    assert_eq!(
        policy.scan_for_violations("log", expected.as_bytes()),
        Ok(())
    );
}

#[test]
fn key_blocks_disappear_from_logs_even_though_they_span_lines() {
    let policy = RedactionPolicy::standard();
    let log = concat!(
        "loading\r\n",
        "-----BEGIN PRIVATE KEY-----\r\nMHcC\r\nAQEE\r\n-----END PRIVATE KEY-----\r\n",
        "Cookie: a=1\r\n",
        "done\r\n",
        "-----BEGIN PRIVATE KEY-----\n",
        "cut off by the next line\n",
        r#"{"level":"INFO","fields":{"message":"next"}}"#,
        "\nlast",
    );
    let expected = concat!(
        "loading\r\n",
        "[REDACTED]\r\n",
        "[REDACTED_HEADER]\r\n",
        "done\r\n",
        "[REDACTED]\n",
        r#"{"level":"INFO","fields":{"message":"next"}}"#,
        "\nlast",
    );
    let redacted = policy.redact_log(log);
    assert_eq!(redacted, expected);
    assert_eq!(
        policy.scan_log_for_violations("log", redacted.as_bytes()),
        Ok(())
    );
}

#[test]
fn a_log_with_one_line_is_not_held_to_document_rules() {
    let policy = RedactionPolicy::standard();
    let line = policy.redact_log(r#"{"token":"abc"}"#);
    assert_eq!(line, r#"{"token":"[REDACTED]"}"#);
    assert_eq!(
        policy.scan_log_for_violations("log", line.as_bytes()),
        Ok(())
    );
    assert!(policy.scan_for_violations("doc", line.as_bytes()).is_err());
}

#[test]
fn scans_explain_what_they_found_without_repeating_it() {
    let policy = RedactionPolicy::standard().with_extra_secret_literal("sample-jwt-abc");
    for (input, reason) in [
        ("x Authorization: hunter2", "authorization or cookie header"),
        ("needs authorization", "denied text"),
        ("Bearer hunter2", "bearer token"),
        ("see sample-jwt-abc", "configured secret"),
        ("password=hunter2", "name marks it as sensitive"),
        (r#"{"a":[{"api_key":"hunter2"}]}"#, "JSON key `api_key`"),
        ("C:\\Users\\hunter2\\x", "home folder path"),
        ("https://a:hunter2@b.test", "user name or password"),
        ("-----BEGIN PRIVATE KEY-----\nhunter2", "private key"),
    ] {
        let violation = policy
            .scan_for_violations("notes.txt", input.as_bytes())
            .expect_err("must be rejected");
        assert_eq!(violation.entry, "notes.txt");
        assert!(violation.reason.contains(reason), "{violation}");
        assert!(!violation.to_string().contains("hunter2"), "{violation}");
    }
}

#[test]
fn strictness_only_concerns_names_whose_value_is_already_gone() {
    let strict = RedactionPolicy::standard();
    let lenient = RedactionPolicy::standard().with_strict_json_keys(false);
    let passes = |policy: &RedactionPolicy, text: &str| {
        policy
            .scan_for_violations("data.json", text.as_bytes())
            .is_ok()
    };
    for text in [r#"{"token":"[REDACTED]"}"#, r#"{"token":null}"#] {
        assert!(!passes(&strict, text) && passes(&lenient, text), "{text}");
    }
    for text in [r#"{"token":"abc"}"#, r#"{"a":[{"secret":1}]}"#] {
        assert!(!passes(&strict, text) && !passes(&lenient, text), "{text}");
    }
    assert!(passes(&strict, r#"{"author":"value"}"#));
}

#[test]
fn violations_name_the_entry() {
    let violation = PrivacyViolation {
        entry: "test.txt".to_owned(),
        reason: "example".to_owned(),
    };
    assert_eq!(
        violation.to_string(),
        "privacy violation in `test.txt`: example"
    );
}

/// Each of these once made the time grow with the square of the length.
#[test]
fn long_lines_are_redacted_in_reasonable_time() {
    let policy = RedactionPolicy::standard();
    for unit in [
        "token=\"\" ",
        "token=(abc ",
        "Cookie: a\n",
        "token=,,,,a",
        "bearer ",
        "/",
        r"\",
        "/home/",
        r"\\server\",
        r"C:\Users\",
        "://a:",
        "%41",
        "%25",
        "name=",
        "name=token ",
        r#""token","#,
        r#"["token",'a"#,
        "--token ",
        "<token>",
        "<token ",
        "form-data; name=token",
        "form-data;\n\n",
        r#"token="""a"#,
        "token:\n",
        "-----BEGIN ",
        "a.",
        r#"\""#,
    ] {
        let input = unit.repeat(200_000 / unit.len());
        let started = std::time::Instant::now();
        let _ = policy.redact_text(&input);
        let elapsed = started.elapsed();
        assert!(elapsed.as_secs() < 5, "{unit:?} took {elapsed:?}");
    }
}

/// Joins random fragments, to try combinations that nobody would write by hand.
#[test]
fn redacted_text_always_passes_the_scan() {
    const FRAGMENTS: [&str; 60] = [
        "token",
        "auth",
        "password",
        "cookie",
        "Authorization",
        "Set-Cookie",
        "Bearer",
        "user",
        "=",
        ":",
        "::",
        "&",
        " ",
        "  ",
        "\t",
        "\n",
        "\r\n",
        ",",
        ";",
        "\"",
        "'",
        "`",
        "\\",
        "\\\"",
        "\\\\\\\"",
        "[",
        "]",
        "{",
        "}",
        "(",
        ")",
        "abc",
        "x1",
        "é",
        "日本",
        "Some(",
        "/home/",
        "/",
        "C:\\Users\\",
        "://",
        "@",
        "[REDACTED]",
        "<HOME>",
        "-----BEGIN PRIVATE KEY-----",
        "name",
        "value",
        "secret: ",
        "--token",
        "--",
        "<token>",
        "</",
        ">",
        r#"("token", "#,
        "form-data; name=token\n\n",
        r#"""""#,
        r"\n",
        "%",
        "%3D",
        "%25",
        r"\\server\users\",
    ];

    let policy = RedactionPolicy::standard()
        .with_extra_secret_literal("x1")
        .with_home_dir(Path::new("/abc"));
    let mut state = 0x2545_F491_4F6C_DD1D_u64;
    let mut next = |bound: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state % bound as u64).expect("small")
    };
    for _ in 0..5_000 {
        let len = 1 + next(14);
        let input: String = (0..len).map(|_| FRAGMENTS[next(FRAGMENTS.len())]).collect();

        let text = policy.redact_text(&input);
        assert_eq!(policy.redact_text(&text), text, "text {input:?}");
        let scan = policy.scan_for_violations("text", text.as_bytes());
        assert_eq!(scan, Ok(()), "text {input:?} became {text:?}");

        let (first, second) = input.split_at(input.floor_char_boundary(input.len() / 2));
        let object = json!({
            &input: 1,
            "message": input,
            "token": [input],
            "pair": [first, second],
            "args": ["--token", first, second],
            "field": { "name": first, "value": second },
        })
        .to_string();
        for line in [&input, &object] {
            let log = policy.redact_log(line);
            assert_eq!(policy.redact_log(&log), log, "log {line:?}");
            let scan = policy.scan_log_for_violations("log", log.as_bytes());
            assert_eq!(scan, Ok(()), "log {line:?} became {log:?}");
        }
    }
}
