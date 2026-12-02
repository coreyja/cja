//! Proc macros for `cja`. Use the `TypedPath` derive through the
//! `cja::server::routes` re-export, not directly.
//!
//! Adapted from axum-macros 0.5.1 `src/typed_path.rs`
//! (MIT, Copyright The axum Authors).

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned};
use syn::{ItemStruct, LitStr, parse_macro_input};

/// Derives `cja::server::routes::TypedPath` for a route struct.
///
/// The `#[typed_path("/posts/{id}")]` attribute names the path. Captures in
/// the path must match the struct's fields. The generated `Display`
/// implementation builds the URL with percent-encoded parameters, and the
/// generated `FromRequestParts` implementation extracts the struct on the
/// handler side (named and tuple structs require `serde::Deserialize`; unit
/// structs do not).
#[proc_macro_derive(TypedPath, attributes(typed_path))]
pub fn derive_typed_path(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = parse_macro_input!(input as ItemStruct);
    expand(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand(item_struct: &ItemStruct) -> syn::Result<TokenStream> {
    let ItemStruct {
        attrs,
        ident,
        generics,
        fields,
        ..
    } = item_struct;

    if !generics.params.is_empty() || generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            generics,
            "`#[derive(TypedPath)]` doesn't support generics",
        ));
    }

    let path = parse_typed_path_attr(attrs)?;

    match fields {
        syn::Fields::Named(fields) => {
            let segments = parse_path(&path)?;
            expand_named_fields(fields, ident, &path, &segments)
        }
        syn::Fields::Unnamed(fields) => {
            let segments = parse_path(&path)?;
            expand_unnamed_fields(fields, ident, &path, &segments)
        }
        syn::Fields::Unit => expand_unit_fields(ident, &path),
    }
}

/// Reads the `#[typed_path("/foo/bar")]` attribute, rejecting the shapes
/// upstream axum-macros rejects: a missing path, or more than one.
fn parse_typed_path_attr(attrs: &[syn::Attribute]) -> syn::Result<LitStr> {
    let mut path = None;
    for attr in attrs {
        if !attr.path().is_ident("typed_path") {
            continue;
        }
        let lit = attr.parse_args::<LitStr>()?;
        if path.replace(lit).is_some() {
            return Err(syn::Error::new_spanned(
                attr,
                "path specified more than once",
            ));
        }
    }
    path.ok_or_else(|| {
        syn::Error::new(
            Span::call_site(),
            "Missing path: `#[typed_path(\"/foo/bar\")]`",
        )
    })
}

/// Validates that a named struct's fields and the path's captures name
/// exactly the same set.
///
/// This is this port's one deliberate extension over upstream axum-macros,
/// which instead surfaces mismatches as pattern errors on the generated
/// destructuring. Erroring here puts the diagnostic on the user's tokens; the
/// destructuring is kept as defense in depth. The first mismatch in each
/// direction is reported (both together when both directions fail).
fn validate_named_captures(
    fields: &syn::FieldsNamed,
    path: &LitStr,
    segments: &[Segment],
) -> syn::Result<()> {
    let captures: Vec<String> = segments
        .iter()
        .filter_map(|segment| match segment {
            Segment::Capture(capture, _) => Some(capture.clone()),
            Segment::Static(_) => None,
        })
        .collect();
    let field_names: Vec<String> = fields
        .named
        .iter()
        .filter_map(|field| field.ident.as_ref().map(ToString::to_string))
        .collect();

    let missing_field = captures.iter().find_map(|capture| {
        (!field_names.contains(capture)).then(|| {
            syn::Error::new(
                path.span(),
                format!("path capture `{capture}` has no matching field"),
            )
        })
    });
    let missing_capture = fields.named.iter().find_map(|field| {
        let ident = field.ident.as_ref()?;
        (!captures.iter().any(|capture| capture == &ident.to_string())).then(|| {
            syn::Error::new(
                ident.span(),
                format!("field `{ident}` has no matching capture in the path"),
            )
        })
    });

    match (missing_field, missing_capture) {
        (None, None) => Ok(()),
        (Some(error), None) | (None, Some(error)) => Err(error),
        (Some(mut error), Some(other)) => {
            error.combine(other);
            Err(error)
        }
    }
}

fn expand_named_fields(
    fields: &syn::FieldsNamed,
    ident: &syn::Ident,
    path: &LitStr,
    segments: &[Segment],
) -> syn::Result<TokenStream> {
    validate_named_captures(fields, path, segments)?;

    let format_str = format_str_from_path(segments);
    let captures = captures_from_path(segments);
    let destructure_self = quote! { #(#captures,)* };

    Ok(combine_impls(
        &typed_path_impl(ident, path),
        &param_display_impl(ident, path, &destructure_self, &format_str, &captures),
        &param_from_request_impl(ident),
    ))
}

fn expand_unnamed_fields(
    fields: &syn::FieldsUnnamed,
    ident: &syn::Ident,
    path: &LitStr,
    segments: &[Segment],
) -> syn::Result<TokenStream> {
    let num_captures = segments
        .iter()
        .filter(|segment| matches!(segment, Segment::Capture(_, _)))
        .count();
    let num_fields = fields.unnamed.len();
    if num_fields != num_captures {
        return Err(syn::Error::new_spanned(
            fields,
            format!(
                "Mismatch in number of captures and fields. Path has {} but struct has {}",
                simple_pluralize(num_captures, "capture"),
                simple_pluralize(num_fields, "field"),
            ),
        ));
    }

    let destructure_self = tuple_destructure_self(segments, path);
    let format_str = format_str_from_path(segments);
    let captures = captures_from_path(segments);

    Ok(combine_impls(
        &typed_path_impl(ident, path),
        &param_display_impl(ident, path, &destructure_self, &format_str, &captures),
        &param_from_request_impl(ident),
    ))
}

/// Positional destructuring for tuple structs: `Self { 0: id, 1: slug, }`,
/// mapping each capture to the field at its position.
fn tuple_destructure_self(segments: &[Segment], path: &LitStr) -> TokenStream {
    let destructure_self = segments
        .iter()
        .filter_map(|segment| match segment {
            Segment::Capture(capture, _) => Some(capture),
            Segment::Static(_) => None,
        })
        .enumerate()
        .map(|(idx, capture)| {
            let idx = syn::Index::from(idx);
            let capture = format_ident!("{}", capture, span = path.span());
            quote_spanned! {path.span()=>
                #idx: #capture,
            }
        });

    quote! { #(#destructure_self)* }
}

fn expand_unit_fields(ident: &syn::Ident, path: &LitStr) -> syn::Result<TokenStream> {
    for segment in parse_path(path)? {
        match segment {
            Segment::Capture(_, span) => {
                return Err(syn::Error::new(
                    span,
                    "Typed paths for unit structs cannot contain captures",
                ));
            }
            Segment::Static(_) => {}
        }
    }

    Ok(combine_impls(
        &typed_path_impl(ident, path),
        &unit_display_impl(ident, path),
        &unit_from_request_impl(ident, path),
    ))
}

fn combine_impls(
    typed_path_impl: &TokenStream,
    display_impl: &TokenStream,
    from_request_impl: &TokenStream,
) -> TokenStream {
    quote! {
        #typed_path_impl
        #display_impl
        #from_request_impl
    }
}

fn typed_path_impl(ident: &syn::Ident, path: &LitStr) -> TokenStream {
    quote_spanned! {path.span()=>
        #[automatically_derived]
        impl ::cja::server::routes::TypedPath for #ident {
            const PATH: &'static str = #path;
        }
    }
}

/// The `Display` implementation shared by named and tuple structs: renders
/// the path, percent-encoding every parameter through `cja`'s `PATH_SEGMENT`
/// set.
///
/// Generated bindings reserve the `__cja_` prefix: the formatter parameter
/// cannot be named `f`, or a capture named `f` would shadow it inside the
/// destructuring (an error pointing into generated code).
fn param_display_impl(
    ident: &syn::Ident,
    path: &LitStr,
    destructure_self: &TokenStream,
    format_str: &str,
    captures: &[syn::Ident],
) -> TokenStream {
    quote_spanned! {path.span()=>
        #[automatically_derived]
        impl ::std::fmt::Display for #ident {
            #[allow(clippy::unnecessary_to_owned)]
            #[allow(clippy::implicit_clone)]
            fn fmt(&self, __cja_formatter: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                let Self { #destructure_self } = self;
                write!(
                    __cja_formatter,
                    #format_str,
                    #(
                        #captures = ::cja::server::routes::__private::utf8_percent_encode(
                            &#captures.to_string(),
                            ::cja::server::routes::__private::PATH_SEGMENT,
                        )
                    ),*
                )
            }
        }
    }
}

/// The `FromRequestParts` implementation shared by named and tuple structs:
/// delegates to `axum::extract::Path<Self>`, so the struct must implement
/// `serde::Deserialize`.
///
/// Generated bindings reserve the `__cja_` prefix so they can never collide
/// with user-named captures in future edits to this impl.
fn param_from_request_impl(ident: &syn::Ident) -> TokenStream {
    quote! {
        #[automatically_derived]
        impl<S> ::cja::server::routes::__private::FromRequestParts<S> for #ident
        where
            S: Send + Sync,
        {
            type Rejection = <::cja::server::routes::__private::Path<Self>
                as ::cja::server::routes::__private::FromRequestParts<S>>::Rejection;

            async fn from_request_parts(
                __cja_parts: &mut ::cja::server::routes::__private::http::request::Parts,
                __cja_state: &S,
            ) -> ::std::result::Result<Self, Self::Rejection> {
                <::cja::server::routes::__private::Path<Self>
                    as ::cja::server::routes::__private::FromRequestParts<S>>::from_request_parts(
                        __cja_parts, __cja_state,
                    )
                    .await
                    .map(|__cja_path| __cja_path.0)
            }
        }
    }
}

fn unit_display_impl(ident: &syn::Ident, path: &LitStr) -> TokenStream {
    quote_spanned! {path.span()=>
        #[automatically_derived]
        impl ::std::fmt::Display for #ident {
            fn fmt(&self, __cja_formatter: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                write!(__cja_formatter, #path)
            }
        }
    }
}

/// The unit-struct special case: no extraction — the request's path must
/// equal the route's literal path. The comparison uses the matchit pattern
/// with its `{{`/`}}` escapes resolved (`__UNESCAPED_PATH`), not the raw
/// `TypedPath::PATH` pattern, because `parts.uri.path()` contains the
/// literal text the route matches. (axum 0.8's `nest` strips the prefix
/// from the request URI before handlers run, so the EXTRACTOR works for a
/// route registered under `.nest()`; links built from the struct never
/// include the nest prefix, so a route whose links must work should declare
/// its full path and register it un-nested or via `.merge()`.)
///
/// Generated bindings reserve the `__cja_` prefix so they cannot collide
/// with user-named captures.
fn unit_from_request_impl(ident: &syn::Ident, path: &LitStr) -> TokenStream {
    let unescaped_path = unescape_matchit_braces(&path.value());
    quote_spanned! {path.span()=>
        impl #ident {
            #[doc(hidden)]
            const __UNESCAPED_PATH: &'static str = #unescaped_path;
        }

        #[automatically_derived]
        impl<S> ::cja::server::routes::__private::FromRequestParts<S> for #ident
        where
            S: Send + Sync,
        {
            type Rejection = ::cja::server::routes::__private::http::StatusCode;

            // `clippy::unused_async_trait_impl` (clippy ≥ 1.99, in pedantic)
            // fires on `async fn` impls of RPITIT trait methods with no
            // `.await`; upstream's shape keeps the `async fn` anyway. The
            // paired `unknown_lints` allow keeps the generated code
            // compiling on toolchains that don't know the lint yet.
            #[allow(unknown_lints, clippy::unused_async_trait_impl)]
            async fn from_request_parts(
                __cja_parts: &mut ::cja::server::routes::__private::http::request::Parts,
                _state: &S,
            ) -> ::std::result::Result<Self, Self::Rejection> {
                if __cja_parts.uri.path() == Self::__UNESCAPED_PATH {
                    Ok(Self)
                } else {
                    Err(::cja::server::routes::__private::http::StatusCode::NOT_FOUND)
                }
            }
        }
    }
}

/// Resolves matchit's brace escapes (`{{` → `{`, `}}` → `}`) to the literal
/// text a route matches. Matchit performs this resolution on patterns when
/// inserting, and `format!` performs the same one on the `Display` format
/// string, so all three agree on what a braced path means.
fn unescape_matchit_braces(path: &str) -> String {
    path.replace("{{", "{").replace("}}", "}")
}

fn simple_pluralize(count: usize, word: &str) -> String {
    if count == 1 {
        format!("{count} {word}")
    } else {
        format!("{count} {word}s")
    }
}

fn format_str_from_path(segments: &[Segment]) -> String {
    segments
        .iter()
        .map(|segment| match segment {
            Segment::Capture(capture, _) => format!("{{{capture}}}"),
            // Static segments pass through to the `write!` format string
            // unmodified: matchit and `format!` share the `{{`/`}}` escape
            // syntax, so a pattern segment like `{{x}}` — which matchit
            // matches as the literal text `{x}` — renders as exactly that
            // literal here, and a link built from it reaches the route.
            // (Re-escaping would double the braces and build links the
            // router 404s.) A lone brace in a static segment is an
            // invalid format literal — a compile error — and matchit
            // rejects such patterns at registration anyway, so it never
            // reaches a working app.
            Segment::Static(segment) => segment.clone(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn captures_from_path(segments: &[Segment]) -> Vec<syn::Ident> {
    segments
        .iter()
        .filter_map(|segment| match segment {
            Segment::Capture(capture, span) => Some(format_ident!("{}", capture, span = *span)),
            Segment::Static(_) => None,
        })
        .collect()
}

fn parse_path(path: &LitStr) -> syn::Result<Vec<Segment>> {
    let value = path.value();
    if value.is_empty() {
        return Err(syn::Error::new_spanned(
            path,
            "paths must start with a `/`. Use \"/\" for root routes",
        ));
    } else if !value.starts_with('/') {
        return Err(syn::Error::new_spanned(path, "paths must start with a `/`"));
    }

    value
        .split('/')
        .map(|segment| {
            if let Some(capture) = segment
                .strip_prefix('{')
                .and_then(|segment| segment.strip_suffix('}'))
                .and_then(|segment| {
                    (!segment.starts_with('{') && !segment.ends_with('}')).then_some(segment)
                })
                .map(|capture| capture.strip_prefix('*').unwrap_or(capture))
            {
                // Capture names become identifiers in the generated
                // destructuring and format arguments, so validate them here:
                // an invalid name (e.g. `{post-id}`) must surface as an
                // error spanned on the path literal, not as a proc-macro
                // panic in `format_ident!` further down.
                //
                // Raw identifiers (`{r#type}`) parse as valid `syn::Ident`s
                // but are not supported in `write!` format strings ("raw
                // identifiers are not supported"), so they are rejected
                // here with a clear message instead.
                if capture.starts_with("r#") {
                    return Err(syn::Error::new_spanned(
                        path,
                        format!(
                            "path capture `{capture}` is a raw identifier, which is not supported; rename the field",
                        ),
                    ));
                }
                if syn::parse_str::<syn::Ident>(capture).is_err() {
                    return Err(syn::Error::new_spanned(
                        path,
                        format!("path capture `{capture}` is not a valid identifier"),
                    ));
                }
                Ok(Segment::Capture(capture.to_owned(), path.span()))
            } else {
                Ok(Segment::Static(segment.to_owned()))
            }
        })
        .collect()
}

enum Segment {
    Capture(String, Span),
    Static(String),
}
