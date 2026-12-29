;; Proof of concept, may change or go.
;;
;; A plugin with one function: greet(name = "you") gives "hello, you".
;; `crates/plugin-wasm-cdylib/src/module.rs` says what a module has to export.
(module
  (memory (export "memory") 1)

  ;; The start of every answer: 8 bytes, the opening quote among them.
  (data (i32.const 0) "\"hello, ")
  ;; What `describe` gives: 88 bytes.
  (data (i32.const 8) "{\"greet\": {\"doc\": \"Greets someone.\", \"params\": {\"name\": \"string\"}, \"returns\": \"string\"}}")

  ;; The first free byte. Nothing is ever freed: every call has a memory of its own.
  (global $free (mut i32) (i32.const 1024))

  ;; Gives `len` bytes to write to.
  (func $alloc (export "alloc") (param $len i32) (result i32)
    ;; Make room first: as many pages of 64 KiB as `len` fills, and one for the rest.
    (drop (memory.grow (i32.add (i32.shr_u (local.get $len) (i32.const 16)) (i32.const 1))))
    (global.get $free)
    (global.set $free (i32.add (global.get $free) (local.get $len))))

  ;; An answer: where it is in the upper half, how long it is in the lower one.
  (func $answer (param $ptr i32) (param $len i32) (result i64)
    (i64.or
      (i64.shl (i64.extend_i32_u (local.get $ptr)) (i64.const 32))
      (i64.extend_i32_u (local.get $len))))

  (func (export "describe") (result i64)
    (call $answer (i32.const 8) (i32.const 88)))

  ;; The arguments are {"name":"you"}. What follows the first 9 bytes, without the brace at the end,
  ;; is `you"`: the name as JSON writes it. It is copied as it is, so a quote or a newline in it
  ;; stays escaped, and the answer is JSON again.
  (func (export "greet") (param $ptr i32) (param $len i32) (result i64)
    (local $out i32)
    (local.set $out (call $alloc (i32.sub (local.get $len) (i32.const 2))))
    ;; memory.copy: to, from, how many bytes.
    (memory.copy (local.get $out) (i32.const 0) (i32.const 8))
    (memory.copy
      (i32.add (local.get $out) (i32.const 8))
      (i32.add (local.get $ptr) (i32.const 9))
      (i32.sub (local.get $len) (i32.const 10)))
    ;; 8 bytes of greeting, and `len - 10` of name.
    (call $answer (local.get $out) (i32.sub (local.get $len) (i32.const 2)))))
