//! Derive macros for BUILD-file target config specs.
//!
//! * `#[derive(Spec)]` — on a struct, generates `from(&HashMap<String, Value>)`
//!   (the top-level config parser) and `schema() -> DriverSchema` (the matching
//!   LSP schema). Per-field `ParamType`s come from each field type's
//!   [`FromSpecValue`] impl, so parser and schema can't drift.
//! * `#[derive(SpecStruct)]` — on a struct, generates a [`FromSpecValue`] impl
//!   for a *nested* object: a `Value::Map` with well-known keys, each parsed
//!   into a field; unknown keys are rejected. Its `spec_param_type` renders as
//!   `map[<union of field types>]`; its `keyed_param_type` (the `KeyedType`
//!   trait) names each key, so the editor flags an unknown one too.
//! * `#[derive(SpecEnum)]` — on a unit-variant enum, generates a
//!   [`FromSpecValue`] that parses a string into a variant (variant name lowered
//!   to `snake_case` by default). `spec_param_type` is the union of the
//!   accepted spellings as literals (`"a" | "b"`), so the LSP offers and checks exactly
//!   what the parser accepts.
//! * `#[derive(SpecUnion)]` — on a newtype-variant enum, a union: parsing tries
//!   each variant's inner type in declared order; schema renders `a | b | c`.
//!
//! Per-field overrides (`Spec` / `SpecStruct`), all under `#[spec(...)]`:
//!   * `rename = "key"`   — config key differs from the field name
//!   * `required`         — mark the field required in the schema (`Spec` only)
//!   * `default = EXPR`   — value used when the key is absent (else `Default`)
//!   * `with = path`      — module exposing `from_spec_value`/`spec_param_type`
//!   * `parse = path`     — function `&Value -> anyhow::Result<T>` for parsing
//!   * `ty = EXPR`        — explicit `ParamType` for the schema. In
//!     `keyed_param_type`, a field without it whose parser takes `None` gets
//!     `| null`; an explicit type is used as written. A nested `SpecStruct`
//!     names its keys there only with `ty = Nested::keyed_param_type()`
//!
//! Doc comments on a field become its schema `doc`.
//!
//! Per-variant overrides (`SpecEnum`), under `#[spec(...)]`:
//!   * `rename = "name"`  — string spelling differs from the `snake_case` ident
//!   * `skip`             — variant is never parsed from a string (used only as
//!     the `#[default]` / absent value, e.g. a `None` variant)

use proc_macro::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Expr, Fields, LitStr, Path, parse_macro_input};

/// Per-field `#[spec(...)]` configuration.
#[derive(Default)]
struct FieldOpts {
    rename: Option<String>,
    required: bool,
    default: Option<Expr>,
    with: Option<Path>,
    parse: Option<Path>,
    ty: Option<Expr>,
}

fn parse_field_opts(attrs: &[syn::Attribute]) -> syn::Result<FieldOpts> {
    let mut opts = FieldOpts::default();
    for attr in attrs {
        if !attr.path().is_ident("spec") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                let lit: LitStr = meta.value()?.parse()?;
                opts.rename = Some(lit.value());
            } else if meta.path.is_ident("required") {
                opts.required = true;
            } else if meta.path.is_ident("default") {
                opts.default = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("with") {
                opts.with = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("parse") {
                opts.parse = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("ty") {
                opts.ty = Some(meta.value()?.parse()?);
            } else {
                return Err(meta.error("unknown `spec` field option"));
            }
            Ok(())
        })?;
    }
    Ok(opts)
}

/// Per-variant `#[spec(...)]` configuration for `SpecEnum`.
#[derive(Default)]
struct VariantOpts {
    rename: Option<String>,
    skip: bool,
}

fn parse_variant_opts(attrs: &[syn::Attribute]) -> syn::Result<VariantOpts> {
    let mut opts = VariantOpts::default();
    for attr in attrs {
        if !attr.path().is_ident("spec") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                let lit: LitStr = meta.value()?.parse()?;
                opts.rename = Some(lit.value());
            } else if meta.path.is_ident("skip") {
                opts.skip = true;
            } else {
                return Err(meta.error("unknown `spec` variant option"));
            }
            Ok(())
        })?;
    }
    Ok(opts)
}

/// Join the text of all `#[doc = "..."]` attributes, trimming each line.
fn doc_string(attrs: &[syn::Attribute]) -> String {
    let mut lines = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let syn::Meta::NameValue(nv) = &attr.meta
            && let Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) = &nv.value
        {
            lines.push(s.value().trim().to_string());
        }
    }
    lines.join(" ").trim().to_string()
}

/// Whether a variant carries the std `#[default]` attribute.
fn has_default_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("default"))
}

/// `CamelCase` → `snake_case`, the default `SpecEnum` variant spelling.
fn snake_case(ident: &str) -> String {
    let mut out = String::new();
    for (i, c) in ident.char_indices() {
        if c.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Codegen shared by `Spec` and `SpecStruct`: for each named field, a statement
/// that reads its key in place from `__m: &HashMap<String, Value>` (parse or
/// default) and counts a hit, the struct-init fragment, the schema
/// `DriverField`, the field's `ParamType`, and the one `keyed_param_type` gives.
struct FieldCodegen {
    parse_stmts: Vec<proc_macro2::TokenStream>,
    field_inits: Vec<proc_macro2::TokenStream>,
    schema_fields: Vec<proc_macro2::TokenStream>,
    param_tys: Vec<proc_macro2::TokenStream>,
    keyed_tys: Vec<proc_macro2::TokenStream>,
    /// Whether any field is a `Deferred<…>`, which is what makes the whole
    /// driver accept `${read://…}` references.
    ///
    /// Derived from the field types, so that a driver changes one field type and
    /// nothing else. An author could forget a separate
    /// `#[spec(accepts_deferred)]`. The host would then refuse the reference and
    /// say that the driver does not take one, although it does.
    any_deferred: bool,
    /// The config key of every field, in declared order. Distinct: a struct
    /// that maps two fields to one key fails to compile.
    keys: Vec<String>,
}

/// Whether `ty` is a `Deferred<…>`, or a container of one.
///
/// This reads the structure of the type, not its token text. A substring match
/// would also accept `DeferredPolicy`, or a module path that contains the word.
/// The driver would then report `accepts_deferred` without support for it, and
/// the host would no longer refuse references that the driver cannot handle.
///
/// Two cases are not seen here. The driver then reports `false`, and the host
/// refuses a reference that the driver could handle, with an error that names
/// the driver:
///
/// * a type alias (`type Role = Deferred<String>`);
/// * a `Deferred` nested inside another `#[derive(Spec)]` struct. This is why
///   the credential driver writes its schema by hand: its references are three
///   levels inside a `sources` list.
fn mentions_deferred(ty: &syn::Type) -> bool {
    let syn::Type::Path(p) = ty else { return false };
    let Some(last) = p.path.segments.last() else {
        return false;
    };
    if last.ident == "Deferred" {
        return true;
    }
    // `Vec<Deferred<String>>`, `Option<Deferred<String>>`.
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return false;
    };
    args.args.iter().any(|a| match a {
        syn::GenericArgument::Type(inner) => mentions_deferred(inner),
        _ => false,
    })
}

fn field_codegen(
    fields: &syn::punctuated::Punctuated<syn::Field, syn::token::Comma>,
) -> syn::Result<FieldCodegen> {
    let mut out = FieldCodegen {
        parse_stmts: Vec::new(),
        field_inits: Vec::new(),
        schema_fields: Vec::new(),
        param_tys: Vec::new(),
        keyed_tys: Vec::new(),
        any_deferred: false,
        keys: Vec::new(),
    };

    for field in fields {
        let ident = field.ident.as_ref().expect("named field");
        let fty = &field.ty;
        let opts = parse_field_opts(&field.attrs)?;
        let deferred = mentions_deferred(fty);
        out.any_deferred |= deferred;
        let key = opts.rename.clone().unwrap_or_else(|| ident.to_string());
        // Each field reads its key in place, so a second field on the same key
        // would read the same value and the unknown-key count would be off.
        if out.keys.contains(&key) {
            return Err(syn::Error::new_spanned(
                field,
                format!("duplicate spec key `{key}`: another field already reads it"),
            ));
        }
        out.keys.push(key.clone());
        let doc = doc_string(&field.attrs);
        let required = opts.required;

        let parse_call = if let Some(p) = &opts.parse {
            quote! { #p(__v) }
        } else if let Some(w) = &opts.with {
            quote! { #w::from_spec_value(__v) }
        } else {
            quote! { <#fty as crate::htspec::FromSpecValue>::from_spec_value(__v) }
        };

        let default_expr = match &opts.default {
            Some(e) => quote! { #e },
            None => quote! { <#fty as ::core::default::Default>::default() },
        };

        let param_ty = if let Some(t) = &opts.ty {
            quote! { #t }
        } else if let Some(w) = &opts.with {
            quote! { #w::spec_param_type() }
        } else {
            quote! { <#fty as crate::htspec::FromSpecValue>::spec_param_type() }
        };

        // A required field with no value is a hard error; otherwise the
        // absent value falls back to its default.
        let absent_arm = if required {
            quote! {
                ::core::option::Option::None =>
                    ::anyhow::bail!("missing required `{}`", #key),
            }
        } else {
            quote! { ::core::option::Option::None => #default_expr, }
        };

        let var = quote::format_ident!("__field_{}", ident);
        out.parse_stmts.push(quote! {
            let #var: #fty = match __m.get(#key) {
                ::core::option::Option::Some(__v) => {
                    __hits += 1;
                    (#parse_call).context(crate::htspec::OptionContext { key: #key })?
                }
                #absent_arm
            };
        });
        out.field_inits.push(quote! { #ident: #var });
        out.schema_fields.push(quote! {
            crate::htspec::DriverField {
                name: #key.to_string(),
                ty: #param_ty,
                doc: #doc.to_string(),
                required: #required,
                deferred: #deferred,
            }
        });
        out.keyed_tys.push(if opts.ty.is_some() {
            param_ty.clone()
        } else {
            quote! { crate::htspec::keyed_field_type(#param_ty, |__v| #parse_call) }
        });
        out.param_tys.push(param_ty);
    }

    Ok(out)
}

/// The field parse statements of `Spec` / `SpecStruct`, then the unknown-key
/// guard. Each field reads its key in place from `__m` and counts a hit, so
/// the config has an unknown key exactly when it holds more keys than hits.
/// Only then are the keys checked against the known ones, so a valid config
/// costs one lookup per field and no map of its own.
fn parse_body(cg: &FieldCodegen) -> proc_macro2::TokenStream {
    let parse_stmts = &cg.parse_stmts;
    let keys = &cg.keys;
    // A struct with no fields never counts a hit.
    let hits = if keys.is_empty() {
        quote! { let __hits: usize = 0; }
    } else {
        quote! { let mut __hits: usize = 0; }
    };
    quote! {
        #hits
        #(#parse_stmts)*
        if __hits != __m.len() {
            const __KNOWN: &[&str] = &[ #(#keys),* ];
            let mut __unknown: ::std::vec::Vec<::std::string::String> = __m
                .keys()
                .filter(|__k| !__KNOWN.contains(&__k.as_str()))
                .cloned()
                .collect();
            __unknown.sort_unstable();
            ::anyhow::bail!(crate::htspec::UnknownOptions {
                keys: __unknown,
                known: __KNOWN,
            });
        }
    }
}

fn named_fields<'a>(
    input: &'a DeriveInput,
    derive: &str,
) -> syn::Result<&'a syn::punctuated::Punctuated<syn::Field, syn::token::Comma>> {
    match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(named) => Ok(&named.named),
            _ => Err(syn::Error::new_spanned(
                &input.ident,
                format!("`{derive}` requires a struct with named fields"),
            )),
        },
        _ => Err(syn::Error::new_spanned(
            &input.ident,
            format!("`{derive}` can only be derived for structs"),
        )),
    }
}

/// `#[derive(Spec)]` — generate `from()` + `schema()` for a top-level config struct.
#[proc_macro_derive(Spec, attributes(spec))]
pub fn derive_spec(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_spec(input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

fn expand_spec(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let fields = named_fields(&input, "Spec")?;
    let cg = field_codegen(fields)?;
    let body = parse_body(&cg);
    let FieldCodegen {
        field_inits,
        schema_fields,
        any_deferred,
        keys,
        ..
    } = cg;

    Ok(quote! {
        // A trait impl rather than an inherent const: the compiler does not
        // report it as dead code when no caller reads it.
        impl crate::htspec::SpecFields for #name {
            const KEYS: &'static [&'static str] = &[ #(#keys),* ];

            fn schema() -> crate::htspec::DriverSchema {
                #name::schema()
            }
        }

        impl #name {
            /// Parse a raw BUILD-file config map into this spec. Unknown keys are
            /// a hard error. Generated by `#[derive(Spec)]`.
            ///
            /// Borrows the config: every field is decoded through
            /// `FromSpecValue::from_spec_value(&Value)`, so nothing is ever moved
            /// out of the map. Taking the map by value would force each driver's
            /// `parse` to deep-clone the config of the `Arc<TargetSpec>`. For a
            /// `go_compile` target, whose map holds one entry per transitive lib,
            /// that clone costs about 5 allocations per dependency edge.
            pub fn from(
                __config: &::std::collections::HashMap<::std::string::String, crate::htvalue::Value>,
            ) -> ::anyhow::Result<Self> {
                use ::anyhow::Context as _;
                let __m = __config;

                #body

                ::core::result::Result::Ok(Self { #(#field_inits),* })
            }

            /// Declarative LSP schema for this spec; field types mirror the
            /// `FromSpecValue` impls used by `from`. Generated by `#[derive(Spec)]`.
            pub fn schema() -> crate::htspec::DriverSchema {
                crate::htspec::DriverSchema {
                    fields: ::std::vec![ #(#schema_fields),* ],
                    accepts_deferred: #any_deferred,
                }
            }
        }
    })
}

/// `#[derive(SpecStruct)]` — a nested config object: a `Value::Map` with
/// well-known keys parsed into struct fields. Implements [`FromSpecValue`].
#[proc_macro_derive(SpecStruct, attributes(spec))]
pub fn derive_spec_struct(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_spec_struct(input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

fn expand_spec_struct(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let fields = named_fields(&input, "SpecStruct")?;
    let cg = field_codegen(fields)?;
    let body = parse_body(&cg);
    let FieldCodegen {
        field_inits,
        param_tys,
        keyed_tys,
        keys,
        ..
    } = cg;

    Ok(quote! {
        impl crate::htspec::FromSpecValue for #name {
            fn from_spec_value(__value: &crate::htvalue::Value) -> ::anyhow::Result<Self> {
                use ::anyhow::Context as _;
                let __m = match __value {
                    crate::htvalue::Value::Map(__m) => __m,
                    __other => ::anyhow::bail!(
                        "invalid: expected a map, got: {}", __other.render()
                    ),
                };

                #body

                ::core::result::Result::Ok(Self { #(#field_inits),* })
            }

            fn spec_param_type() -> crate::htvalue::signature::ParamType {
                crate::htvalue::signature::ParamType::map(
                    crate::htvalue::signature::ParamType::union(::std::vec![ #(#param_tys),* ])
                )
            }
        }

        impl crate::htspec::KeyedType for #name {
            fn keyed_param_type() -> crate::htvalue::signature::ParamType {
                crate::htvalue::signature::ParamType::strukt(::std::vec![
                    #((#keys, #keyed_tys)),*
                ])
            }
        }
    })
}

/// `#[derive(SpecEnum)]` — a string-valued enum: each unit variant maps to its
/// `snake_case` name (override with `#[spec(rename = "...")]`). A `#[default]`
/// variant additionally accepts a null value; `#[spec(skip)]` excludes a variant
/// from string parsing. Implements [`FromSpecValue`].
#[proc_macro_derive(SpecEnum, attributes(spec))]
pub fn derive_spec_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_spec_enum(input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

fn expand_spec_enum(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let variants = match &input.data {
        Data::Enum(e) => &e.variants,
        _ => {
            return Err(syn::Error::new_spanned(
                name,
                "`SpecEnum` can only be derived for enums",
            ));
        }
    };

    let mut match_arms = Vec::new();
    let mut valid_names = Vec::new();
    let mut has_default = false;
    for variant in variants {
        let vident = &variant.ident;
        if !matches!(variant.fields, Fields::Unit) {
            return Err(syn::Error::new_spanned(
                vident,
                "`SpecEnum` variants must be unit variants",
            ));
        }
        if has_default_attr(&variant.attrs) {
            has_default = true;
        }
        let opts = parse_variant_opts(&variant.attrs)?;
        if opts.skip {
            continue;
        }
        let key = opts
            .rename
            .unwrap_or_else(|| snake_case(&vident.to_string()));
        match_arms.push(quote! { #key => ::core::result::Result::Ok(#name::#vident), });
        valid_names.push(key);
    }

    // The schema of an empty set would be an empty union, which no value can
    // satisfy.
    if valid_names.is_empty() {
        return Err(syn::Error::new_spanned(
            name,
            "`SpecEnum` needs at least one variant that is not `#[spec(skip)]`",
        ));
    }
    let valid = valid_names.join(", ");
    let null_arm = if has_default {
        quote! {
            if let crate::htvalue::Value::Null() = __value {
                return ::core::result::Result::Ok(<Self as ::core::default::Default>::default());
            }
        }
    } else {
        quote! {}
    };

    Ok(quote! {
        impl crate::htspec::FromSpecValue for #name {
            fn from_spec_value(__value: &crate::htvalue::Value) -> ::anyhow::Result<Self> {
                #null_arm
                let __s = <::std::string::String as crate::htspec::FromSpecValue>::from_spec_value(__value)?;
                match __s.as_str() {
                    #(#match_arms)*
                    __other => ::anyhow::bail!(
                        "invalid: expected one of [{}], got: {}",
                        #valid,
                        crate::htvalue::quote_str(__other)
                    ),
                }
            }

            fn spec_param_type() -> crate::htvalue::signature::ParamType {
                crate::htvalue::signature::ParamType::one_of([
                    #(#valid_names),*
                ])
            }
        }
    })
}

/// `#[derive(SpecUnion)]` — a config value accepting one of several shapes.
///
/// Each enum variant must be a newtype (one unnamed field). Parsing tries the
/// variants in declared order, returning the first that succeeds; the schema is
/// the union of the variants' element types.
#[proc_macro_derive(SpecUnion)]
pub fn derive_spec_union(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_spec_union(input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

fn expand_spec_union(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let variants = match &input.data {
        Data::Enum(e) => &e.variants,
        _ => {
            return Err(syn::Error::new_spanned(
                name,
                "`SpecUnion` can only be derived for enums",
            ));
        }
    };

    let mut try_arms = Vec::new();
    let mut member_tys = Vec::new();
    for variant in variants {
        let vident = &variant.ident;
        let inner = match &variant.fields {
            Fields::Unnamed(f) if f.unnamed.len() == 1 => {
                &f.unnamed.first().expect("len == 1 checked").ty
            }
            _ => {
                return Err(syn::Error::new_spanned(
                    vident,
                    "`SpecUnion` variants must be newtypes (exactly one unnamed field)",
                ));
            }
        };
        try_arms.push(quote! {
            if let ::core::result::Result::Ok(__x) =
                <#inner as crate::htspec::FromSpecValue>::from_spec_value(__v)
            {
                return ::core::result::Result::Ok(#name::#vident(__x));
            }
        });
        member_tys.push(quote! {
            <#inner as crate::htspec::FromSpecValue>::spec_param_type()
        });
    }

    Ok(quote! {
        impl crate::htspec::FromSpecValue for #name {
            fn from_spec_value(__v: &crate::htvalue::Value) -> ::anyhow::Result<Self> {
                #(#try_arms)*
                ::anyhow::bail!(
                    "invalid: expected {}, got: {}",
                    <Self as crate::htspec::FromSpecValue>::spec_param_type().render(),
                    __v.render()
                )
            }

            fn spec_param_type() -> crate::htvalue::signature::ParamType {
                crate::htvalue::signature::ParamType::union(::std::vec![ #(#member_tys),* ])
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type Expand = fn(DeriveInput) -> syn::Result<proc_macro2::TokenStream>;

    fn expand_err(input: DeriveInput, expand: Expand) -> String {
        match expand(input) {
            Ok(_) => panic!("expected the derive to refuse the struct"),
            Err(e) => e.to_string(),
        }
    }

    /// Two fields on one key would read the same value: a compile error, for
    /// a rename onto another field's name and for two equal renames alike.
    #[test]
    fn a_duplicate_key_fails_to_compile() {
        let onto_a_name: DeriveInput = syn::parse_quote! {
            struct S {
                out: String,
                #[spec(rename = "out")]
                outputs: String,
            }
        };
        let two_renames: DeriveInput = syn::parse_quote! {
            struct S {
                #[spec(rename = "k")]
                a: String,
                #[spec(rename = "k")]
                b: String,
            }
        };
        let expanders: [Expand; 2] = [expand_spec, expand_spec_struct];
        for expand in expanders {
            assert_eq!(
                expand_err(onto_a_name.clone(), expand),
                "duplicate spec key `out`: another field already reads it"
            );
            assert_eq!(
                expand_err(two_renames.clone(), expand),
                "duplicate spec key `k`: another field already reads it"
            );
        }
    }

    #[test]
    fn distinct_keys_expand() {
        let input: DeriveInput = syn::parse_quote! {
            struct S {
                out: String,
                #[spec(rename = "outputs")]
                o: String,
            }
        };
        expand_spec(input.clone()).expect("Spec expands");
        expand_spec_struct(input).expect("SpecStruct expands");
    }
}
