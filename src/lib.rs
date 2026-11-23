// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2026 John Ray <996351336@qq.com>

mod class;

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::{format_ident, quote};
use syn::punctuated::Punctuated;
use syn::{
    DeriveInput, Error, Expr, ExprLit, ItemFn, ItemImpl, ItemStruct, Lit, LitByteStr, Meta, Path,
    Token, parse_macro_input,
};

// ---------------------------------------------------------------------------
// #[zq_function]
// ---------------------------------------------------------------------------

/// Marks a function as callable from JavaScript.
///
/// The signature must be:
/// ```ignore
/// fn name(ctx: ZqCtx, cc: ZqCallInfo) -> Result<ZqValue<'_>, ZqError>
/// ```
///
/// - `ctx: ZqCtx` — callback context (by value, Copy).
/// - `cc: ZqCallInfo` — provides `this()`, `len()`, `arg()`, `arg_as()`.
/// - Returns `Result<ZqValue<'_>, ZqError>` — the JS return value or error.
///
/// The function produces a `ZqFieldDef` (kind `ZQ_FIELD_FUNC`), so it can be
/// listed in `#[zq_module(exports = [...])]` as a function export.
#[proc_macro_attribute]
pub fn zq_function(attr: TokenStream, item: TokenStream) -> TokenStream {
    let func = parse_macro_input!(item as ItemFn);
    let args = parse_macro_input!(attr with Punctuated::<Meta, Token![,]>::parse_terminated);

    match expand_function(func, args) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// Marks a function as a lazy value module export (kind `ZQ_FIELD_VALUE`).
///
/// The signature must be:
/// ```ignore
/// fn name(ctx: ZqCtx) -> Result<ZqValue<'_>, ZqError>
/// ```
///
/// The value is built at module-evaluation time with a real `ZqRawCtx`, so it can
/// be any JS value (string, number, object, array, ...).
#[proc_macro_attribute]
pub fn zq_export(attr: TokenStream, item: TokenStream) -> TokenStream {
    let func = parse_macro_input!(item as ItemFn);
    let args = parse_macro_input!(attr with Punctuated::<Meta, Token![,]>::parse_terminated);

    match expand_export(func, args) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// Generates the module entry point (`zq_module_register`).
///
/// `exports = [f1, c1, v1, ...]` lists every `#[zq_function]` / `#[zq_class]` /
/// `#[zq_export]` item to publish; each produces a `ZqFieldDef`. The list is
/// compiled into a `ZqFieldDef` array that the host materializes.
///
/// `name` is a decorative module label (host identity is the dylib URL).
///
/// `version = "1.2.3"` sets the module's informational semantic version,
/// reported as `ZqModuleInfo.module_version` (default: the extension crate's
/// `CARGO_PKG_VERSION`). It is for diagnostics only, never for compatibility.
///
/// `finalize = my_fn` optionally registers a runtime-finalize hook
/// `fn(*mut ZqRuntime)`, called once per runtime that imported this module when
/// that runtime is torn down. Use it to release runtime-scoped native state
/// (thread_locals, boxed GC-trace opaques); it must not call any JS API.
///
/// The annotated function is ALWAYS the module init hook (any name works; the
/// standard is `module_init`), always registered — the host runs it once at
/// evaluation time with a real `ZqRawCtx`. Two signature forms:
/// `fn module_init(ctx: ZqCtx) -> Result<(), ZqError>` for real init logic, or
/// an empty `fn module_init() {}` for a registered no-op init.
#[proc_macro_attribute]
pub fn zq_module(attr: TokenStream, item: TokenStream) -> TokenStream {
    let func = parse_macro_input!(item as ItemFn);
    let args = parse_macro_input!(attr with Punctuated::<Meta, Token![,]>::parse_terminated);

    match expand_module(func, args) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

// ---------------------------------------------------------------------------
// #[zq_class]
// ---------------------------------------------------------------------------

/// Declares a native class from a payload struct.
///
/// Generates the `ZqClassDef` (with a `finalize` that drops the boxed payload,
/// a `gc_trace` that runs the payload's `ZqGcTrace` impl, and a `call` wired to
/// the `#[zq_class_impl]` constructor) plus helpers:
///
/// - `class_def() -> &'static ZqClassDef`
/// - `register(ZqCtx) -> Result<(), ZqError>`
/// - `new_instance(ZqCtx, payload) -> Result<ZqValue, ZqError>` (with payload)
/// - `with_payload(val, f) / with_payload_mut(val, f)` (with payload; `payload`/`payload_mut` deprecated)
///
/// `name` is the JS class name (defaults to the struct name); `payload`
/// optionally names the struct holding per-instance state. A class without
/// `payload` has no native state (like `def_native_object!`'s `()` payload).
///
/// `extends = Base` declares inheritance from another `#[zq_class]` type. The
/// host chains `Child.prototype` onto `Base.prototype` and `Child` onto `Base`
/// when it registers the class, so a child instance finds every parent member.
/// `Base` must be a `#[zq_class]` type in scope; both sides get the link at
/// registration time, so declaration order in the module does not matter.
///
/// Note this is *member lookup* inheritance, not `super`: a `#[zq_method]` body
/// is Rust and has no `super` syntax, so a child that needs the parent's
/// behaviour calls `Base::the_method(ctx, cc)` explicitly.
///
/// `gc_trace` is wired whenever `payload` is present (fool-proof: forgetting a
/// needed trace is a use-after-free). Pass `payload_no_gc` to opt out when the
/// payload is known to hold no GC nodes — the per-instance trace call is then
/// skipped entirely. `payload_no_gc` with a `ZqGcTrace`-holding payload is unsafe.
///
/// Every `#[zq_class]` struct must be paired with a `#[zq_class_impl]` impl
/// block in the same module, which provides the constructor and methods.
#[proc_macro_attribute]
pub fn zq_class(attr: TokenStream, item: TokenStream) -> TokenStream {
    let st = parse_macro_input!(item as ItemStruct);
    let args = parse_macro_input!(attr with Punctuated::<Meta, Token![,]>::parse_terminated);

    match class::expand_class(st, args) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// Fills in a `#[zq_class]` class's behavior. The attribute goes on the
/// inherent `impl` block of the class struct: `fn constructor` is recognized
/// as the constructor body, `#[zq_method]` methods become instance methods
/// (installed on the prototype, `ee.method(...)`), and `#[zq_static_method]`
/// methods become static methods (installed on the constructor). The impl
/// block stays intact, so methods remain callable from Rust.
#[proc_macro_attribute]
pub fn zq_class_impl(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let im = parse_macro_input!(item as ItemImpl);

    match class::expand_class_impl(im) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// Marks a method inside a `#[zq_class_impl]` block as an instance method
/// (on the prototype). No-op outside that context; supports
/// `#[zq_method(name = "js_name", get, set, magic = N)]`.
#[proc_macro_attribute]
pub fn zq_method(_attr: TokenStream, item: TokenStream) -> TokenStream {
    item
}

/// Marks a method inside a `#[zq_class_impl]` block as a static method
/// (on the constructor). No-op outside that context; supports
/// `#[zq_static_method(name = "js_name", get, set, magic = N)]`.
#[proc_macro_attribute]
pub fn zq_static_method(_attr: TokenStream, item: TokenStream) -> TokenStream {
    item
}

/// Derives `ZqGcTrace` for a struct by tracing each field.
#[proc_macro_derive(ZqGcTrace)]
pub fn derive_gc_trace(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let ident = input.ident;
    let fields = match &input.data {
        syn::Data::Struct(s) => &s.fields,
        _ => {
            return Error::new_spanned(&ident, "ZqGcTrace can only be derived on structs")
                .to_compile_error()
                .into();
        }
    };
    let traces = fields.iter().map(|f| {
        let name = f.ident.as_ref().expect("ZqGcTrace requires named fields");
        quote! {
            ::zuqe_zapi::ZqGcTrace::trace(&self.#name, gcx);
        }
    });
    (quote! {
        impl ::zuqe_zapi::ZqGcTrace for #ident {
            fn trace(&self, gcx: &mut ::zuqe_zapi::ZqGcTraceCtx) {
                #(#traces)*
            }
        }
    })
    .into()
}

// ---------------------------------------------------------------------------
// expand_function
// ---------------------------------------------------------------------------

fn expand_function(
    func: ItemFn,
    args: Punctuated<Meta, Token![,]>,
) -> syn::Result<proc_macro2::TokenStream> {
    let fn_name = func.sig.ident.clone();
    let vis = func.vis.clone();

    // Every `#[zq_function]` stacked below the one being expanded arrives on
    // this same item (the attribute being expanded is *not* in `func.attrs` - it
    // arrives as `attr`). Reading them here and stripping them from the body is
    // what makes stacking work: left in place, each would expand separately
    // against the already-renamed body and collide.
    let mut names: Vec<(String, i32)> = vec![(
        func_arg_name(&args)?.unwrap_or_else(|| fn_name.to_string()),
        magic_arg(&args)?,
    )];
    let mut kept_attrs = Vec::new();
    for attr in func.attrs.iter() {
        if attr.path().is_ident("zq_function") {
            let extra = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
            names.push((
                func_arg_name(&extra)?.unwrap_or_else(|| fn_name.to_string()),
                magic_arg(&extra)?,
            ));
        } else {
            // doc comments, `cfg`, and anything else the user attached: keep.
            kept_attrs.push(attr.clone());
        }
    }
    for (i, (n, _)) in names.iter().enumerate() {
        if let Some((j, _)) = names[..i].iter().find(|(p, _)| p == n) {
            return Err(Error::new(
                func.sig.ident.span(),
                format!(
                    "#[zq_function] stack publishes the JS name `{n}` twice (entries {j} and {i}); names must be unique"
                ),
            ));
        }
    }

    // Validate signature: 2 params, return Result<ZqValue<'_>, ZqError>
    if func.sig.inputs.len() != 2 {
        return Err(Error::new_spanned(
            &func.sig,
            "#[zq_function] requires signature: fn name(ZqCtx, ZqCallInfo) -> Result<ZqValue, ZqError>",
        ));
    }

    let trampoline_fn = format_ident!("__zq_trampoline_{}", fn_name);
    let impl_fn = format_ident!("__zq_impl_{}", fn_name);
    let fields_const = format_ident!("__ZQ_FIELDS_{}", fn_name);
    let mut body = func;
    body.sig.ident = impl_fn.clone();
    body.vis = syn::Visibility::Inherited;
    body.attrs = kept_attrs;

    // One field per stacked attribute, all sharing the single trampoline above.
    // The trampoline reads `cc.magic()`, so the per-field magic is what tells
    // the body which name it was called under.
    let n_fields = names.len();
    let field_defs = names.iter().map(|(n, m)| {
        let mut name_bytes = n.as_bytes().to_vec();
        name_bytes.push(0);
        let name_lit = LitByteStr::new(&name_bytes, Span::call_site());
        quote! {
            ::zuqe_zapi::ffi::ZqFieldDef::func(
                #name_lit.as_ptr() as *const ::core::ffi::c_char,
                #trampoline_fn,
                0,
                #m,
            )
        }
    });

    Ok(quote! {
        // The body is renamed to `__zq_impl_<fn_name>`, so a CamelCase
        // `fn_name` (which the marker type below effectively requires) would
        // otherwise trip `non_snake_case` on a name we invented.
        #[doc(hidden)]
        #[allow(non_snake_case)]
        #body

        #[doc(hidden)]
        #[allow(non_snake_case)]
        unsafe extern "C" fn #trampoline_fn(
            __env: ::zuqe_zapi::__private::ZqRawCtx,
            __info: *mut ::zuqe_zapi::ffi::ZqCallInfoS,
        ) -> ::zuqe_zapi::__private::ZqRawValue {
            let __ctx = unsafe { ::zuqe_zapi::ZqCtx::from(__env) };
            let __cc = ::zuqe_zapi::ZqCallInfo::new(__info);
            match #impl_fn(__ctx, __cc) {
                Ok(__v) => __v.raw(),
                Err(_) => ::zuqe_zapi::ZqValue::exception_value(),
            }
        }

        // Marker type so `#[zq_module(exports = [...])]` can reference this item
        // and `trampoline()` has something to hang off. It keeps the user's fn
        // name, so a snake_case fn would otherwise trip `non_camel_case_types`.
        #[allow(non_camel_case_types)]
        #vis struct #fn_name;

        // Every JS name this body answers to, one `ZqFieldDef` each.
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        const #fields_const: [::zuqe_zapi::ffi::ZqFieldDef; #n_fields] = [#(#field_defs),*];

        impl #fn_name {
            #[allow(dead_code)]
            #vis const fn trampoline() -> ::zuqe_zapi::ffi::ZqBodyFn {
                #trampoline_fn
            }

            #[allow(dead_code)]
            #vis fn call<'a>(
                __ctx: ::zuqe_zapi::ZqCtx<'a>,
                __cc: ::zuqe_zapi::ZqCallInfo<'a>,
            ) -> Result<::zuqe_zapi::ZqValue<'a>, ::zuqe_zapi::ZqError> {
                #impl_fn(__ctx, __cc)
            }

            /// The first `ZqFieldDef` of this function. Use [`Self::items`] to
            /// publish every name a stacked attribute added.
            #vis const fn item() -> ::zuqe_zapi::ffi::ZqFieldDef {
                #fields_const[0]
            }

            /// All `ZqFieldDef`s this body publishes - one per `#[zq_function]`.
            #vis const fn items() -> &'static [::zuqe_zapi::ffi::ZqFieldDef] {
                &#fields_const
            }
        }
    })
}

// ---------------------------------------------------------------------------
// expand_export
// ---------------------------------------------------------------------------

fn expand_export(
    func: ItemFn,
    args: Punctuated<Meta, Token![,]>,
) -> syn::Result<proc_macro2::TokenStream> {
    let fn_name = func.sig.ident.clone();
    let js_name = func_arg_name(&args)?.unwrap_or_else(|| fn_name.to_string());

    // Validate signature: 1 param (ctx), returns Result<ZqValue, ZqError>.
    if func.sig.inputs.len() != 1 {
        return Err(Error::new_spanned(
            &func.sig,
            "#[zq_export] requires signature: fn name(ZqCtx) -> Result<ZqValue, ZqError>",
        ));
    }

    let impl_fn = format_ident!("__zq_impl_{}", fn_name);
    let value_fn = format_ident!("__zq_value_{}", fn_name);
    let fields_const = format_ident!("__ZQ_FIELDS_{}", fn_name);
    let mut body = func;
    body.sig.ident = impl_fn.clone();
    body.vis = syn::Visibility::Inherited;

    let mut name_bytes = js_name.as_bytes().to_vec();
    name_bytes.push(0);
    let name_lit = LitByteStr::new(&name_bytes, Span::call_site());

    Ok(quote! {
        #[doc(hidden)]
        #body

        #[doc(hidden)]
        #[allow(non_snake_case)]
        unsafe extern "C" fn #value_fn(
            __env: ::zuqe_zapi::ffi::ZqRawCtx,
            __out: *mut ::zuqe_zapi::ffi::ZqRawValue,
        ) -> i32 {
            let __ctx = unsafe { ::zuqe_zapi::ZqCtx::from(__env) };
            match #impl_fn(__ctx) {
                Ok(__v) => {
                    unsafe { *__out = __v.raw() };
                    0
                }
                Err(_) => 1,
            }
        }

        // Marker type so `#[zq_module(exports = [...])]` can reference this item.
        #[doc(hidden)]
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy)]
        struct #fn_name;

        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        const #fields_const: [::zuqe_zapi::ffi::ZqFieldDef; 1] = [
            ::zuqe_zapi::ffi::ZqFieldDef::value(
                #name_lit.as_ptr() as *const ::core::ffi::c_char,
                #value_fn,
            )
        ];

        impl #fn_name {
            /// The `ZqFieldDef` for this value (for `#[zq_module(exports = ...)]`).
            pub const fn item() -> ::zuqe_zapi::ffi::ZqFieldDef {
                #fields_const[0]
            }

            /// All `ZqFieldDef`s this body publishes. `exports` concatenates
            /// slices, so every export kind has the same shape.
            pub const fn items() -> &'static [::zuqe_zapi::ffi::ZqFieldDef] {
                &#fields_const
            }
        }
    })
}

// ---------------------------------------------------------------------------
// expand_module
// ---------------------------------------------------------------------------

struct ModuleArgs {
    name: Option<String>,
    /// Informational semantic version (`version = "1.2.3"`); defaults to the
    /// extension crate's `CARGO_PKG_VERSION`.
    version: Option<String>,
    /// Inline list `exports = [a, b, c]` (each item exposes `::item() -> ZqFieldDef`).
    exports: Vec<Path>,
    /// Named slice `exports = MY_EXPORTS` (a `const`/`static` `[ZqFieldDef; _]`),
    /// referenced directly instead of an inline list.
    exports_named: Option<Path>,
    /// Optional runtime-finalize hook: a `fn(*mut ZqRuntime)` called once per
    /// runtime that imported this module, when that runtime is torn down.
    finalize: Option<Path>,
}

fn parse_path_list(expr: &Expr) -> syn::Result<Vec<Path>> {
    let Expr::Array(arr) = expr else {
        return Err(Error::new_spanned(expr, "expected `[path, path, ..]`"));
    };
    arr.elems
        .iter()
        .map(|e| match e {
            Expr::Path(p) => Ok(p.path.clone()),
            other => Err(Error::new_spanned(other, "expected a path")),
        })
        .collect()
}

fn parse_module_args(args: &Punctuated<Meta, Token![,]>) -> syn::Result<ModuleArgs> {
    let mut out = ModuleArgs {
        name: None,
        version: None,
        exports: Vec::new(),
        exports_named: None,
        finalize: None,
    };
    for meta in args {
        match meta {
            Meta::NameValue(nv) if nv.path.is_ident("name") => {
                let Expr::Lit(ExprLit {
                    lit: Lit::Str(s), ..
                }) = &nv.value
                else {
                    return Err(Error::new_spanned(
                        &nv.value,
                        "`name` must be a string literal",
                    ));
                };
                out.name = Some(s.value());
            }
            Meta::NameValue(nv) if nv.path.is_ident("version") => {
                let Expr::Lit(ExprLit {
                    lit: Lit::Str(s), ..
                }) = &nv.value
                else {
                    return Err(Error::new_spanned(
                        &nv.value,
                        "`version` must be a string literal",
                    ));
                };
                out.version = Some(s.value());
            }
            Meta::NameValue(nv) if nv.path.is_ident("exports") => match &nv.value {
                Expr::Array(_) => out.exports = parse_path_list(&nv.value)?,
                Expr::Path(p) => out.exports_named = Some(p.path.clone()),
                other => {
                    return Err(Error::new_spanned(
                        other,
                        "`exports` must be a `[item, ..]` list or a path to a `[ZqFieldDef; _]` const",
                    ));
                }
            },
            Meta::NameValue(nv) if nv.path.is_ident("finalize") => {
                let Expr::Path(p) = &nv.value else {
                    return Err(Error::new_spanned(
                        &nv.value,
                        "`finalize` must be a path to a `fn(*mut ZqRuntime)`",
                    ));
                };
                out.finalize = Some(p.path.clone());
            }
            other => {
                return Err(Error::new_spanned(
                    other,
                    "expected `name`, `version`, `exports`, or `finalize`",
                ));
            }
        }
    }
    Ok(out)
}

fn expand_module(
    func: ItemFn,
    args: Punctuated<Meta, Token![,]>,
) -> syn::Result<proc_macro2::TokenStream> {
    let parsed = parse_module_args(&args)?;
    let fn_name = func.sig.ident.clone();

    // The annotated function is ALWAYS the module init hook (any name; standard
    // is `module_init`), always registered. Two signature forms:
    //   - `fn module_init(ctx: ZqCtx) -> Result<(), ZqError>` — real init logic;
    //   - `fn module_init() {}` — empty init (registered, runs once, no-op).
    let init_takes_ctx = match func.sig.inputs.len() {
        0 => false,
        1 => true,
        n => {
            return Err(Error::new_spanned(
                &func.sig,
                format!("`#[zq_module]` init hook must take 0 or 1 parameter (got {n})"),
            ));
        }
    };

    let mut func = func;
    func.attrs.push(syn::parse_quote!(#[allow(dead_code)]));

    // Optional decorative module name (host identity is the dylib URL).
    let name_ptr = match &parsed.name {
        Some(n) => {
            let mut b = n.as_bytes().to_vec();
            b.push(0);
            let lit = LitByteStr::new(&b, Span::call_site());
            quote! { #lit.as_ptr() as *const ::core::ffi::c_char }
        }
        None => quote! { ::core::ptr::null() },
    };

    // Informational semantic version: an explicit `version = "..."`, or the
    // extension crate's own `CARGO_PKG_VERSION` resolved where the macro
    // expands (the consumer crate, not this proc-macro crate).
    let module_version_ptr = match &parsed.version {
        Some(v) => {
            let mut b = v.as_bytes().to_vec();
            b.push(0);
            let lit = LitByteStr::new(&b, Span::call_site());
            quote! { #lit.as_ptr() as *const ::core::ffi::c_char }
        }
        None => quote! {
            ::core::concat!(::core::env!("CARGO_PKG_VERSION"), "\0").as_ptr()
                as *const ::core::ffi::c_char
        },
    };

    // Module init hook: wrapped so the host can call it at evaluation time
    // with a real `ZqRawCtx`; non-zero return signals failure. Always registered
    // (an empty `fn module_init() {}` is a registered no-op init).
    let init_body = if init_takes_ctx {
        quote! {
            let __ctx = unsafe { ::zuqe_zapi::ZqCtx::from(__env) };
            match #fn_name(&__ctx) {
                Ok(()) => 0,
                Err(_) => 1,
            }
        }
    } else {
        quote! {
            #fn_name();
            0
        }
    };
    let init_tramp = quote! {
        #[doc(hidden)]
        #[allow(non_snake_case)]
        #[allow(unused_variables)]
        unsafe extern "C" fn __zq_module_init(__env: ::zuqe_zapi::ffi::ZqRawCtx) -> i32 {
            #init_body
        }
    };
    let init_expr = quote! { Some(__zq_module_init) };

    // Either a named `const`/`static` slice of `ZqFieldDef`, or an inline list built
    // by concatenating each item's `::items()`. Items publish a slice rather than
    // a single field so a stacked `#[zq_function]` can contribute several names.
    let exports_expr = if let Some(named) = &parsed.exports_named {
        quote! { #named.iter().copied().collect::<::std::vec::Vec<_>>() }
    } else {
        let exports_items = &parsed.exports;
        quote! {
            ::std::vec![
                #(#exports_items::items()),*
            ].concat()
        }
    };

    // Optional runtime-finalize trampoline: `fn(*mut ZqRuntime)` → C ABI taking
    // the opaque runtime handle. Emitted as a nested fn so it has a stable address.
    let runtime_finalize_expr = match &parsed.finalize {
        Some(path) => quote! {
            Some({
                unsafe extern "C" fn __zq_runtime_finalize(
                    __rt: *mut ::zuqe_zapi::ffi::ZqRuntime,
                ) {
                    #path(__rt);
                }
                __zq_runtime_finalize
            })
        },
        None => quote! { ::core::option::Option::None },
    };

    Ok(quote! {
        #func
        #init_tramp

        // `no_mangle` requires a literal name, so the two contract symbols are
        // spelled here as item names; the const block below asserts they match
        // `zuqe_zapi::ffi::ZQ_MODULE_REGISTER_SYMBOL` / `ZQ_MODULE_ABI_SYMBOL`.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn zq_module_register(
            __api: *mut ::zuqe_zapi::ffi::ZqApi,
            __api_size: usize,
            __path: *const ::core::ffi::c_char,
        ) -> *const ::zuqe_zapi::ffi::ZqModuleInfo {
            debug_assert!(!__api.is_null());

            // Refuse a table built from a different layout before dereferencing
            // it. The host reports its size as an argument; null means "no
            // descriptor", which the host reports as an incompatible table.
            if __api_size != ::std::mem::size_of::<::zuqe_zapi::ffi::ZqApi>() {
                return ::core::ptr::null();
            }

            unsafe {
                ::zuqe_zapi::__private::zapi_init(__api as *const _);
                // Stash the host-provided dylib path (see `zuqe_zapi::module_path`).
                ::zuqe_zapi::__private::path_init(__path);
            };

            // The descriptor is owned by the extension and initialized once, so
            // every later import of the same dylib returns the same one.
            static __ZQ_MODULE_INFO: ::std::sync::OnceLock<
                ::zuqe_zapi::ffi::ZqModuleInfo,
            > = ::std::sync::OnceLock::new();

            __ZQ_MODULE_INFO.get_or_init(|| {
                // Materialize the exports into a leaked slice that stays valid
                // for the process lifetime (the library is dlopen'd once and
                // kept alive by the host).
                let __exports: ::std::vec::Vec<::zuqe_zapi::ffi::ZqFieldDef> = #exports_expr;
                let __exports = ::std::boxed::Box::leak(__exports.into_boxed_slice());

                ::zuqe_zapi::ffi::ZqModuleInfo {
                    name: #name_ptr,
                    module_version: #module_version_ptr,
                    exports_len: __exports.len(),
                    exports: __exports.as_ptr(),
                    init: #init_expr,
                    runtime_finalize: #runtime_finalize_expr,
                }
            }) as *const _
        }

        // The entry point must match the signature the host resolves, defined
        // once in `zuqe_zapi::ffi`.
        #[doc(hidden)]
        const _: ::zuqe_zapi::ffi::ZqModuleRegisterFn = zq_module_register;

        // ABI marker: the packed zapi version this extension was built against
        // (high 16 bits = ABI, low 16 = API). The host probes this before
        // invoking `zq_module_register` and refuses extensions whose ABI falls
        // outside its accepted window — including extensions that predate the
        // marker and therefore carry the older entry signature, which must never
        // be called through the new `(api, api_size, path)` shape. Named like the
        // entry point: both are host-probed ABI contract symbols, not internals.
        // The name must match `zuqe_zapi::ffi::ZQ_MODULE_ABI_SYMBOL`; `no_mangle`
        // takes a literal, so it is repeated here.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn zq_module_abi() -> u32 {
            ::zuqe_zapi::__private::ZQ_VERSION_PACKED
        }

        // The exported names above are literals; fail the build if either drifts
        // from the contract constant the host resolves.
        #[doc(hidden)]
        const _: () = {
            const fn __zq_symbol_eq(actual: &[u8], expected: &[u8]) -> bool {
                if actual.len() != expected.len() {
                    return false;
                }
                let mut i = 0;
                while i < actual.len() {
                    if actual[i] != expected[i] {
                        return false;
                    }
                    i += 1;
                }
                true
            }
            assert!(
                __zq_symbol_eq(
                    ::zuqe_zapi::ffi::ZQ_MODULE_REGISTER_SYMBOL.as_bytes(),
                    b"zq_module_register",
                ),
                "exported entry name must equal ZQ_MODULE_REGISTER_SYMBOL",
            );
            assert!(
                __zq_symbol_eq(
                    ::zuqe_zapi::ffi::ZQ_MODULE_ABI_SYMBOL.as_bytes(),
                    b"zq_module_abi",
                ),
                "exported ABI marker name must equal ZQ_MODULE_ABI_SYMBOL",
            );
        };
    })
}

fn magic_arg(args: &Punctuated<Meta, Token![,]>) -> syn::Result<i32> {
    let mut magic = 0i32;
    for meta in args {
        let Meta::NameValue(nv) = meta else {
            continue;
        };
        if nv.path.is_ident("magic") {
            let Expr::Lit(ExprLit {
                lit: Lit::Int(i), ..
            }) = &nv.value
            else {
                return Err(Error::new_spanned(
                    &nv.value,
                    "`magic` must be an integer literal",
                ));
            };
            magic = i.base10_parse()?;
        }
    }
    Ok(magic)
}

// ---------------------------------------------------------------------------
// shared helpers
// ---------------------------------------------------------------------------

fn func_arg_name(args: &Punctuated<Meta, Token![,]>) -> syn::Result<Option<String>> {
    let mut out = None;
    for meta in args {
        let Meta::NameValue(nv) = meta else {
            continue;
        };
        if nv.path.is_ident("name") {
            let Expr::Lit(ExprLit {
                lit: Lit::Str(s), ..
            }) = &nv.value
            else {
                return Err(Error::new_spanned(
                    &nv.value,
                    "`name` must be a string literal",
                ));
            };
            out = Some(s.value());
        }
    }
    Ok(out)
}
