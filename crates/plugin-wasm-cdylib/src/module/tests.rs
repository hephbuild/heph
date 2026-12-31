use super::*;
use serde_json::json;

const HELLO: &str = include_str!("../../../../plugins/hello_wasm/hello.wat");

/// The exports that every module needs, except `describe`. `alloc` always returns the start of the
/// memory.
const BASICS: &str = r#"
    (memory (export "memory") 1)
    (func (export "alloc") (param i32) (result i32) (i32.const 0))"#;

fn load(wat: &str) -> Result<Module> {
    Module::load(wat.as_bytes())
}

/// A module that starts with `head`. Its `describe` returns `described`, which is at byte 1024.
fn describing(head: &str, described: &str) -> String {
    let answer = (1024_u64 << 32) | described.len() as u64;
    let text = described.replace('"', "\\\"");
    format!(
        r#"(module {head} (data (i32.const 1024) "{text}")
            (func (export "describe") (result i64) (i64.const {answer})))"#
    )
}

/// A module with a function `f`, which takes no arguments and has the code `body`. `head` is the rest
/// of the module.
fn with_f(head: &str, returns: &str, body: &str) -> Module {
    let f = format!(r#"(func (export "f") (param i32 i32) (result i64) {body})"#);
    let described = format!(r#"{{"f": {{"params": {{}}, "returns": "{returns}"}}}}"#);
    load(&describing(&format!("{head} {f}"), &described)).expect("a good module")
}

fn call_f(module: &Module) -> Result<Value> {
    module.call("f", &Map::new())
}

fn arguments(json: Value) -> Map<String, Value> {
    serde_json::from_value(json).expect("an object")
}

fn error<T: std::fmt::Debug>(result: Result<T>) -> String {
    format!("{:#}", result.expect_err("an error"))
}

fn greet(module: &Module, name: &str) -> Value {
    let answer = module.call("greet", &arguments(json!({ "name": name })));
    answer.expect("greet answers")
}

#[test]
fn the_example_greets_as_text_and_as_binary() {
    let binary = wat::parse_str(HELLO).expect("compile the example");
    let long = "é\"\\\n".repeat(50_000);
    for bytes in [HELLO.as_bytes(), &binary] {
        let module = Module::load(bytes).expect("load the example");
        let greet_is = Function {
            doc: "Greets someone.".into(),
            params: [("name".to_owned(), Type::String)].into(),
            returns: Type::String,
        };
        assert_eq!(module.functions(), &[("greet".to_owned(), greet_is)].into());
        for name in [
            "you",
            "",
            "\"",
            "\\",
            "\\\"",
            "a\nb\tc\0",
            "é 世界 🦀",
            "}",
            &long,
        ] {
            assert_eq!(greet(&module, name), json!(format!("hello, {name}")));
        }
    }
}

#[test]
fn a_broken_module_is_the_guests_fault() {
    let importing = r#"(module (import "env" "clock" (func)))"#;
    let no_memory = r#"(module (func (export "alloc") (param i32) (result i32) (i32.const 0)))"#;
    let memory_is_a_function = r#"(module (func (export "memory")))"#;
    let no_alloc = r#"(module (memory (export "memory") 1))"#;
    let wrong_alloc = r#"(module (memory (export "memory") 1)
        (func (export "alloc") (param i64 i32)))"#;
    let no_describe = format!("(module {BASICS})");
    let answers = |described| describing(BASICS, described);
    let starts = |code| describing(&format!("{BASICS} (func $s {code}) (start $s)"), "{}");
    let memory = |pages: u32| {
        let head = BASICS.replace("\"memory\") 1", &format!("\"memory\") {pages}"));
        describing(&head, "{}")
    };
    let table = |table: &str| describing(&format!("{BASICS} {table}"), "{}");
    let too_big = "`describe` failed: it asked for more memory or tables than allowed (64 MiB of \
                   memory)";

    let cases: Vec<(&str, String, &str)> = vec![
        (
            "an empty file",
            String::new(),
            "not a WebAssembly module: expected at least one module field\n     \
             --> <anon>:1:1\n      |\n    1 | \n      | ^",
        ),
        (
            "an empty module",
            "(module)".into(),
            "exports no memory `memory`",
        ),
        (
            "an import",
            importing.into(),
            "imports \"clock\" from \"env\", and a module may import nothing",
        ),
        ("no memory", no_memory.into(), "exports no memory `memory`"),
        (
            "a function `memory`",
            memory_is_a_function.into(),
            "exports no memory `memory`",
        ),
        ("no alloc", no_alloc.into(), "exports no function \"alloc\""),
        (
            "a wrong alloc",
            wrong_alloc.into(),
            "exports \"alloc\" as (i64, i32) -> (), not (i32) -> (i32)",
        ),
        (
            "no describe",
            no_describe,
            "exports no function \"describe\"",
        ),
        (
            "a function it lacks",
            answers(r#"{"f": {"params": {}, "returns": "any"}}"#),
            "`describe` lists \"f\": exports no function \"f\"",
        ),
        (
            "a function of another type",
            answers(r#"{"alloc": {"params": {}, "returns": "any"}}"#),
            "`describe` lists \"alloc\": exports \"alloc\" as (i32) -> (i32), not (i32, i32) -> (i64)",
        ),
        (
            "no JSON",
            answers("greet"),
            "`describe` gives something else than a list of functions: expected value at line 1 \
             column 1",
        ),
        (
            "an unknown type",
            answers(r#"{"f": {"params": {}, "returns": "float"}}"#),
            "`describe` gives something else than a list of functions: unknown variant `float`, \
             expected one of `string`, `int`, `bool`, `any` at line 1 column 39",
        ),
        (
            "an unknown field",
            answers(r#"{"f": {"params": {}, "returns": "any", "pure": true}}"#),
            "`describe` gives something else than a list of functions: unknown field `pure`, \
             expected one of `doc`, `params`, `returns` at line 1 column 45",
        ),
        (
            "a start that traps",
            starts("unreachable"),
            "`describe` failed: wasm `unreachable` instruction executed",
        ),
        (
            "a start that never ends",
            starts("(loop $l (br $l))"),
            "`describe` failed: it took more than 50 million steps",
        ),
        ("a big memory", memory(1025), too_big),
        ("a big table", table("(table 100001 funcref)"), too_big),
        (
            "many tables",
            table(&"(table 1 funcref)".repeat(11)),
            too_big,
        ),
        (
            "two memories",
            table("(memory 1)"),
            "not a WebAssembly module: the Wasm module exceeds the limit of 1 memories",
        ),
    ];
    for (what, wat, expected) in cases {
        assert_eq!(error(load(&wat)), expected, "{what}");
    }
    load(&memory(1024)).expect("64 MiB are allowed");
}

/// This checks only the start of each message, because the rest comes from the parser.
#[test]
fn a_file_that_is_no_module_is_refused() {
    let component = wat::parse_str("(component)").expect("a component");
    let truncated = wat::parse_str(HELLO).expect("compile the example");
    let truncated = truncated.get(..100).expect("a longer module");
    let ill_typed = r#"(module (func (result i32) (i64.const 0)))"#;
    for bytes in [
        b"\x7fELF\xff".as_slice(),
        b"hello",
        b"\0asm",
        &component,
        truncated,
        ill_typed.as_bytes(),
    ] {
        let message = error(Module::load(bytes));
        assert!(
            message.starts_with("not a WebAssembly module: "),
            "{message}"
        );
    }
}

#[test]
fn a_failing_call_is_the_guests_fault() {
    // A module that answers `text`, which is at the start of the memory.
    let answers = |returns: &str, text: &str| {
        let data = format!("{BASICS} (data (i32.const 0) \"{text}\")");
        // Moves `alloc` to byte 512. Otherwise the arguments, `{}`, would overwrite `text`.
        let head = data.replace("(i32.const 0))", "(i32.const 512))");
        let len = text.replace("\\ff", "?").replace("\\22", "?").len();
        with_f(&head, returns, &format!("(i64.const {len})"))
    };
    let runs = |code: &str| with_f(BASICS, "any", &format!("{code} (i64.const 0)"));
    let wrong = "the answer has the wrong type: ";
    let too_big = "it asked for more memory or tables than allowed (64 MiB of memory)";
    let deep = "[".repeat(200);

    let cases: Vec<(&str, Module, String)> = vec![
        (
            "a trap",
            runs("unreachable"),
            "wasm `unreachable` instruction executed".into(),
        ),
        (
            "an endless loop",
            runs("(loop $l (br $l))"),
            "it took more than 50 million steps".into(),
        ),
        (
            "endless recursion",
            with_f(
                &format!("{BASICS} (func $r (call $r))"),
                "any",
                "(call $r) (i64.const 0)",
            ),
            "call stack exhausted".into(),
        ),
        (
            "too much memory",
            runs("(drop (memory.grow (i32.const 1024)))"),
            too_big.into(),
        ),
        (
            "too big a table",
            with_f(
                &format!("{BASICS} (table $t 1 funcref)"),
                "any",
                "(drop (table.grow $t (ref.null func) (i32.const 100000))) (i64.const 0)",
            ),
            too_big.into(),
        ),
        (
            "a read outside the memory",
            runs("(drop (i32.load (i32.const -1)))"),
            "out of bounds memory access".into(),
        ),
        (
            "no UTF-8",
            answers("any", "\\ff"),
            "the answer is not UTF-8: invalid utf-8 sequence of 1 bytes from index 0".into(),
        ),
        (
            "no JSON",
            answers("any", "hello"),
            "the answer is not JSON: expected value at line 1 column 1".into(),
        ),
        (
            "two values",
            answers("any", "1 2"),
            "the answer is not JSON: trailing characters at line 1 column 3".into(),
        ),
        (
            "too deep",
            answers("any", &deep),
            "the answer is not JSON: recursion limit exceeded at line 1 column 128".into(),
        ),
        (
            "a bool",
            answers("string", "true"),
            format!("{wrong}declared string, is bool"),
        ),
        (
            "null",
            answers("string", "null"),
            format!("{wrong}declared string, is null"),
        ),
        (
            "a string",
            answers("int", "\\221\\22"),
            format!("{wrong}declared int, is string"),
        ),
        (
            "a list",
            answers("bool", "[1]"),
            format!("{wrong}declared bool, is a list"),
        ),
        (
            "an object",
            answers("bool", "{}"),
            format!("{wrong}declared bool, is an object"),
        ),
        (
            "a fraction",
            answers("int", "1.0"),
            format!("{wrong}declared int, is a number that is no 64-bit int"),
        ),
        (
            "a big number",
            answers("int", "9223372036854775808"),
            format!("{wrong}declared int, is a number that is no 64-bit int"),
        ),
    ];
    for (what, module, expected) in cases {
        assert_eq!(error(call_f(&module)), expected, "{what}");
    }

    let min = answers("int", "-9223372036854775808");
    assert_eq!(call_f(&min).expect("an int"), json!(i64::MIN));
    assert_eq!(call_f(&answers("any", "null")).expect("any"), Value::Null);
}

#[test]
fn the_next_call_works_after_a_failed_one() {
    // `f` traps for `{"no":true}`, which has 11 bytes. For `{"no":false}` it answers with the 5 bytes
    // from byte 6, which are `false`.
    let f = r#"(func (export "f") (param $ptr i32) (param $len i32) (result i64)
        (if (i32.eq (local.get $len) (i32.const 11)) (then unreachable))
        (i64.const 0x6_00000005))"#;
    let described = r#"{"f": {"params": {"no": "bool"}, "returns": "bool"}}"#;
    let module = load(&describing(&format!("{BASICS} {f}"), described)).expect("a good module");
    let call = |no| module.call("f", &arguments(json!({ "no": no })));
    assert_eq!(error(call(true)), "wasm `unreachable` instruction executed");
    assert_eq!(call(false).expect("the next call works"), json!(false));
}

#[test]
fn where_an_answer_may_be() {
    // The memory has 65536 bytes.
    let outside = |ptr: u32, len: u32| {
        format!("it answered {len} bytes at {ptr}, outside its memory of 65536 bytes")
    };
    let no_json = |why: &str| format!("the answer is not JSON: {why}");
    let nothing = "EOF while parsing a value at line 1 column 0";
    let last = 65535;
    let end = 65536;
    let cases: [(u32, u32, String); 10] = [
        (0, 0, no_json(nothing)),
        (end, 0, no_json(nothing)),
        (0, end, no_json("expected value at line 1 column 1")),
        (end + 1, 0, outside(end + 1, 0)),
        (end, 1, outside(end, 1)),
        (last, 2, outside(last, 2)),
        (0, end + 1, outside(0, end + 1)),
        // The module sees this pointer as a negative number.
        (u32::MAX, 1, outside(u32::MAX, 1)),
        (0, u32::MAX, outside(0, u32::MAX)),
        // The sum of the two does not fit into 32 bits.
        (u32::MAX, u32::MAX, outside(u32::MAX, u32::MAX)),
    ];
    // `alloc` puts the arguments at byte 512, so the memory starts with zeros.
    let head = r#"(memory (export "memory") 1)
        (func (export "alloc") (param i32) (result i32) (i32.const 512))"#;
    for (ptr, len, expected) in cases {
        let answer = (u64::from(ptr) << 32) | u64::from(len);
        let module = with_f(head, "any", &format!("(i64.const {answer})"));
        assert_eq!(error(call_f(&module)), expected, "{len} bytes at {ptr}");
    }
}

#[test]
fn an_answer_has_at_most_a_mebibyte() {
    // A module that answers a JSON string of `len` bytes: a quote at byte 0, a quote at `last`, and
    // spaces between them.
    let answers = |len: u32| {
        let last = len - 1;
        let head = r#"(memory (export "memory") 17)
            (func (export "alloc") (param i32) (result i32) (i32.const 1100000))"#;
        let code = format!(
            "(memory.fill (i32.const 0) (i32.const 32) (i32.const {len}))
             (i32.store8 (i32.const 0) (i32.const 34))
             (i32.store8 (i32.const {last}) (i32.const 34))
             (i64.const {len})"
        );
        with_f(head, "string", &code)
    };
    let most = 1 << 20;
    let spaces = " ".repeat(most as usize - 2);
    assert_eq!(call_f(&answers(most)).expect("1 MiB"), json!(spaces));
    let why = error(call_f(&answers(most + 1)));
    let says = "it answered 1048577 bytes, more than allowed (1 MiB)";
    assert_eq!(why, says);
}

#[test]
fn where_the_arguments_may_go() {
    for (ptr, given) in [
        (-1, u32::MAX),
        (i32::MIN, 1 << 31),
        (65536, 65536),
        (65535, 65535),
    ] {
        let head = format!(
            r#"(memory (export "memory") 1)
            (func (export "alloc") (param i32) (result i32) (i32.const {ptr}))"#
        );
        assert_eq!(
            error(call_f(&with_f(&head, "any", "(i64.const 0)"))),
            format!("`alloc` gave 2 bytes at {given}, outside its memory of 65536 bytes")
        );
    }
    // The arguments `{}` fit into the last two bytes of the memory. The module answers with them.
    let head = r#"(memory (export "memory") 1)
        (func (export "alloc") (param i32) (result i32) (i32.const 65534))"#;
    let module = with_f(head, "any", "(i64.const 0xfffe_00000002)");
    assert_eq!(call_f(&module).expect("it fits"), json!({}));
}

#[test]
fn arguments_are_checked_and_sorted() {
    // `f` answers with its arguments.
    let f = r#"(func (export "f") (param $ptr i32) (param $len i32) (result i64)
        (i64.extend_i32_u (local.get $len)))"#;
    let described =
        r#"{"f": {"params": {"n": "int", "a": "any", "s": "string"}, "returns": "any"}}"#;
    let module = load(&describing(&format!("{BASICS} {f}"), described)).expect("a good module");
    let call = |json| module.call("f", &arguments(json));

    let all = json!({"s": "é", "n": -1, "a": [null, 1.5]});
    assert_eq!(call(all.clone()).expect("all of them"), all);
    for (json, expected) in [
        (json!({"n": 1, "a": 1}), "the argument \"s\" is missing"),
        (json!({"b": 1}), "there is no parameter \"b\""),
        (json!({"n": "1"}), "argument \"n\": declared int, is string"),
    ] {
        assert_eq!(error(call(json)), expected);
    }
    assert_eq!(error(module.call("g", &Map::new())), "no function \"g\"");
}

#[test]
fn nothing_is_left_between_two_calls() {
    // `f` counts its calls in a global and in the memory. Its answer is 1 only if both start at zero.
    let head = format!("{BASICS} (global $calls (mut i32) (i32.const 0))");
    let body = r#"
        (global.set $calls (i32.add (global.get $calls) (i32.const 1)))
        (i32.store8 (i32.const 600) (i32.add (i32.load8_u (i32.const 600)) (global.get $calls)))
        (i32.store8 (i32.const 0) (i32.add (i32.const 48) (i32.load8_u (i32.const 600))))
        (i64.const 1)"#;
    let module = with_f(&head, "int", body);
    for _ in 0..3 {
        assert_eq!(call_f(&module).expect("it counts"), json!(1));
    }
}

#[test]
fn two_threads_call_at_once() {
    let module = load(HELLO).expect("load the example");
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|threads| {
        for name in ["one", "two"] {
            let (module, start) = (&module, &start);
            threads.spawn(move || {
                start.wait();
                for n in 0..100 {
                    let name = format!("{name} {n}");
                    assert_eq!(greet(module, &name), json!(format!("hello, {name}")));
                }
            });
        }
    });
}

/// The limit on steps does not apply to compiling. Without the limits tested here, a module could keep
/// heph busy with compiling it.
#[test]
fn a_module_with_too_much_to_compile_is_refused() {
    let with = |globals: usize| {
        let globals = "(global i32 (i32.const 0))".repeat(globals);
        load(&HELLO.replacen("(module", &format!("(module {globals}"), 1)).map(drop)
    };
    with(900).expect("few enough");
    let why = format!("{:#}", with(1001).expect_err("too many"));
    assert!(why.starts_with("not a WebAssembly module: "), "{why}");
    assert!(why.contains("global"), "{why}");
}
