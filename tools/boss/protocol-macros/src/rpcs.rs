//! Generate typed RPC payloads and splice their wire variants into the legacy enums.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::{Expr, Fields, Ident, Token, Variant, braced};

pub struct Definitions {
    requests: Vec<Request>,
    replies: Vec<Variant>,
}

struct Request {
    variant: Variant,
    replies: Vec<Ident>,
    contract: Expr,
    background: Expr,
    bind: Vec<Ident>,
}

impl Parse for Definitions {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut requests = Vec::new();
        let request_input;
        braced!(request_input in input);
        while !request_input.is_empty() {
            let mut variant: Variant = request_input.parse()?;
            let index = variant
                .attrs
                .iter()
                .position(|a| a.path().is_ident("rpc"))
                .ok_or_else(|| syn::Error::new_spanned(&variant, "request requires rpc metadata"))?;
            let attr = variant.attrs.remove(index);
            let (mut reply, mut contract, mut background, mut bind) = (None, None, None, Vec::new());
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("reply") {
                    if reply.is_some() {
                        return Err(meta.error("duplicate reply"));
                    }
                    let value = meta.value()?;
                    if value.peek(syn::token::Bracket) {
                        let names;
                        syn::bracketed!(names in value);
                        reply = Some(names.parse_terminated(Ident::parse, Token![,])?.into_iter().collect());
                    } else {
                        reply = Some(vec![value.parse()?]);
                    }
                } else if meta.path.is_ident("contract") {
                    if contract.is_some() {
                        return Err(meta.error("duplicate contract"));
                    }
                    contract = Some(meta.value()?.parse()?);
                } else if meta.path.is_ident("background") {
                    if background.is_some() {
                        return Err(meta.error("duplicate background permission"));
                    }
                    background = Some(meta.value()?.parse()?);
                } else if meta.path.is_ident("bind") {
                    if !bind.is_empty() {
                        return Err(meta.error("duplicate binding"));
                    }
                    let value = meta.value()?;
                    if value.peek(syn::token::Bracket) {
                        let names;
                        syn::bracketed!(names in value);
                        bind = names.parse_terminated(Ident::parse, Token![,])?.into_iter().collect();
                    } else {
                        bind = vec![value.parse()?];
                    }
                } else {
                    return Err(meta.error("expected reply, contract, background, or bind"));
                }
                Ok(())
            })?;
            let missing = || syn::Error::new_spanned(&variant, "reply, contract and background are required");
            requests.push(Request {
                replies: reply.ok_or_else(missing)?,
                contract: contract.ok_or_else(missing)?,
                background: background.ok_or_else(missing)?,
                bind,
                variant,
            });
            request_input.parse::<Token![,]>()?;
        }
        let reply_input;
        braced!(reply_input in input);
        let replies = reply_input
            .parse_terminated(Variant::parse, Token![,])?
            .into_iter()
            .collect();
        Ok(Self { requests, replies })
    }
}

fn pattern(variant: &Variant, prefix: TokenStream, ignored: bool) -> TokenStream {
    let name = &variant.ident;
    shape(variant, quote!(#prefix::#name), ignored)
}

fn shape(variant: &Variant, path: TokenStream, ignored: bool) -> TokenStream {
    let fields = variant
        .fields
        .iter()
        .enumerate()
        .map(|(i, f)| f.ident.clone().unwrap_or_else(|| format_ident!("field_{i}")));
    match &variant.fields {
        Fields::Named(_) if ignored => quote!(#path { .. }),
        Fields::Unnamed(fields) if ignored && fields.unnamed.len() == 1 => quote!(#path(_)),
        Fields::Unnamed(_) if ignored => quote!(#path(..)),
        Fields::Named(_) => quote!(#path { #(#fields),* }),
        Fields::Unnamed(_) => quote!(#path(#(#fields),*)),
        Fields::Unit => quote!(#path),
    }
}

fn payload(variant: &Variant, wire: TokenStream) -> TokenStream {
    let name = &variant.ident;
    let mut fields = variant.fields.clone();
    let with_builder = fields.len() > 5 && matches!(fields, Fields::Named(_));
    for field in &mut fields {
        field.vis = syn::parse_quote!(pub);
        let defaulted = with_builder
            && field.attrs.iter().filter(|a| a.path().is_ident("serde")).any(|a| {
                a.parse_args_with(syn::punctuated::Punctuated::<syn::Meta, Token![,]>::parse_terminated)
                    .is_ok_and(|items| {
                        items
                            .iter()
                            .any(|m| matches!(m, syn::Meta::Path(path) if path.is_ident("default")))
                    })
            });
        field.attrs.retain(|a| a.path().is_ident("doc"));
        if defaulted
            && !matches!(&field.ty, syn::Type::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "Option"))
        {
            field.attrs.push(syn::parse_quote!(#[builder(default)]));
        }
    }
    let semi = (!matches!(fields, Fields::Named(_))).then(|| quote!(;));
    let from = pattern(variant, quote!(Self), false);
    let to = pattern(variant, wire.clone(), false);
    let structure = shape(variant, quote!(#name), false);
    let builder = with_builder.then(|| {
        quote! {
            #[derive(bon::Builder)]
            #[builder(on(String, into))]
        }
    });
    quote! {
        #[derive(Debug, Clone)]
        #builder
        pub struct #name #fields #semi

        impl From<#name> for #wire {
            fn from(value: #name) -> Self {
                let #structure = value;
                #from
            }
        }
        impl TryFrom<#wire> for #name {
            type Error = Box<#wire>;
            fn try_from(value: #wire) -> Result<Self, Self::Error> {
                match value {
                    #to => Ok(#structure),
                    other => Err(Box::new(other)),
                }
            }
        }
    }
}

/// Whether every branch of a contract expression is `bulk_read` or `live_read`,
/// the only contracts that are both replay-safe and reads.
fn is_replay_safe_read(contract: &Expr) -> bool {
    let tail =
        |block: &syn::Block| matches!(block.stmts.as_slice(), [syn::Stmt::Expr(e, None)] if is_replay_safe_read(e));
    match contract {
        Expr::Call(call) => {
            matches!(&*call.func, Expr::Path(f) if f.path.is_ident("bulk_read") || f.path.is_ident("live_read"))
        }
        Expr::Block(block) => tail(&block.block),
        Expr::If(branch) => {
            tail(&branch.then_branch)
                && branch
                    .else_branch
                    .as_ref()
                    .is_some_and(|(_, other)| is_replay_safe_read(other))
        }
        Expr::Match(choice) => !choice.arms.is_empty() && choice.arms.iter().all(|arm| is_replay_safe_read(&arm.body)),
        _ => false,
    }
}

pub fn expand(definitions: Definitions) -> syn::Result<TokenStream> {
    let mut request_payloads = Vec::new();
    let mut contracts = Vec::new();
    let mut background = Vec::new();
    let mut request_variants = Vec::new();
    let mut routes = Vec::new();
    let mut reply_groups = Vec::new();
    let reply_variants = &definitions.replies;
    let mut names = std::collections::HashSet::new();
    for request in &definitions.requests {
        let Request {
            variant,
            replies,
            contract,
            background: allowed,
            bind,
        } = request;
        let name = &variant.ident;
        let background_literal = match allowed {
            Expr::Lit(expr_lit) => match &expr_lit.lit {
                syn::Lit::Bool(value) => Some(value.value),
                _ => None,
            },
            _ => None,
        };
        if background_literal == Some(true) && !is_replay_safe_read(contract) {
            return Err(syn::Error::new_spanned(
                contract,
                "background = true requires a bulk_read or live_read contract on every branch",
            ));
        }
        if background_literal.is_none() && bind.is_empty() {
            return Err(syn::Error::new_spanned(
                allowed,
                "conditional background expression requires bind = [...]",
            ));
        }
        if !names.insert(name.to_string()) {
            return Err(syn::Error::new_spanned(name, "duplicate RPC request"));
        }
        for reply in replies {
            if !reply_variants.iter().any(|r| r.ident == *reply) {
                return Err(syn::Error::new_spanned(reply, "RPC reply is not declared"));
            }
        }
        let reply = match replies.as_slice() {
            [] => None,
            [reply] => Some(reply.clone()),
            _ => {
                let group = format_ident!("{name}Reply");
                let arms = replies.iter().map(|reply| {
                    let variant = reply_variants.iter().find(|v| v.ident == *reply).unwrap();
                    let wire = pattern(variant, quote!(crate::FrontendEvent), false);
                    let value = shape(variant, quote!(#reply), false);
                    quote!(#wire => Ok(Self::#reply(Box::new(#value))))
                });
                reply_groups.push(quote! {
                    #[derive(Debug, Clone)]
                    pub enum #group { #(#replies(Box<#replies>)),* }
                    impl TryFrom<crate::FrontendEvent> for #group {
                        type Error = Box<crate::FrontendEvent>;
                        fn try_from(value: crate::FrontendEvent) -> Result<Self, Self::Error> {
                            match value { #(#arms,)* other => Err(Box::new(other)) }
                        }
                    }
                    impl From<#group> for crate::FrontendEvent {
                        fn from(value: #group) -> Self {
                            match value { #(#group::#replies(reply) => (*reply).into()),* }
                        }
                    }
                });
                Some(group)
            }
        };
        let payload = payload(variant, quote!(crate::FrontendRequest));
        let route_pattern = pattern(variant, quote!($crate::FrontendRequest), false);
        let route_value = shape(variant, quote!($crate::rpc::#name), false);
        routes.push(quote! {
            (@collect $request:expr, [$($arms:tt)*], [$($legacy:tt)*];
                #name => $handler:expr, $($rest:tt)*) => {
                $crate::dispatch_rpcs!(@collect $request,
                    [$($arms)* #route_pattern => ($handler)(#route_value),],
                    [$($legacy)*]; $($rest)*)
            };
        });
        let rpc_request_impl = reply.map(|reply| {
            quote! {
                impl crate::rpc::RpcRequest for #name {
                    type Reply = replies::#reply;
                }
            }
        });
        request_payloads.push(quote! {
            #payload
            #rpc_request_impl
        });
        let ignored = pattern(variant, quote!(R), true);
        let selected = if bind.is_empty() {
            ignored.clone()
        } else if variant.fields.len() == bind.len() {
            quote!(R::#name { #(#bind),* })
        } else {
            quote!(R::#name { #(#bind),*, .. })
        };
        contracts.push(quote!(#selected => #contract));
        if let Some(value) = background_literal {
            background.push(quote!(#ignored => #value));
        } else {
            background.push(quote!(#selected => {
                let allowed: bool = #allowed;
                if allowed {
                    let contract = #contract;
                    let safe = contract.replay == crate::ReplayContract::Always
                        && matches!(contract.admission, crate::AdmissionLane::Bulk | crate::AdmissionLane::Live);
                    debug_assert!(safe, "conditional background read must be a replay-safe bulk or live read");
                    safe
                } else {
                    false
                }
            }));
        }
        request_variants.push(variant);
    }
    let reply_payloads = reply_variants.iter().map(|v| payload(v, quote!(crate::FrontendEvent)));
    let request_names = definitions.requests.iter().map(|r| r.variant.ident.to_string());
    let reply_names = reply_variants.iter().map(|r| r.ident.to_string());
    Ok(quote! {
        #(#request_payloads)*
        pub mod replies {
            use super::*;
            #(#reply_payloads)*
            #(#reply_groups)*
        }

        macro_rules! rpc_requests {
            ($($legacy:tt)*) => {
                #[derive(Debug, Clone, Serialize, Deserialize)]
                #[serde(tag = "type", rename_all = "snake_case")]
                pub enum FrontendRequest { #(#request_variants,)* $($legacy)* }
            };
        }
        pub(crate) use rpc_requests;

        macro_rules! rpc_events {
            ($($legacy:tt)*) => {
                #[derive(Debug, Clone, Serialize, Deserialize, boss_protocol_macros::EventTraversal)]
                #[serde(tag = "type", rename_all = "snake_case")]
                pub enum FrontendEvent { #(#reply_variants,)* $($legacy)* }
            };
        }
        pub(crate) use rpc_events;

        macro_rules! rpc_contract {
            ($request:expr; $($legacy:tt)*) => {
                match $request { #(#contracts,)* $($legacy)* }
            };
        }
        pub(crate) use rpc_contract;

        /// Unpack typed requests once, preserving guards and exhaustive legacy arms.
        #[macro_export]
        macro_rules! dispatch_rpcs {
            ($request:expr; before { $($before:tt)* }
                typed { $($typed:tt)* } legacy { $($legacy:tt)* }) => {
                $crate::dispatch_rpcs!(@collect $request, [$($before)*], [$($legacy)*]; $($typed)*)
            };
            (@collect $request:expr, [$($arms:tt)*], [$($legacy:tt)*];) => {
                match $request { $($arms)* $($legacy)* }
            };
            #(#routes)*
        }

        /// The converted vocabulary, derived from the same declarations as the enum.
        pub const REQUEST_NAMES: &[&str] = &[#(#request_names),*];

        #[cfg(test)]
        pub(crate) const REPLY_NAMES: &[&str] = &[#(#reply_names),*];

        fn declared_background_read(request: &crate::FrontendRequest) -> bool {
            use crate::FrontendRequest as R;
            match request { #(#background,)* }
        }

        #[cfg(test)]
        pub(crate) const CONTRACT_ROWS: &[&str] = &[#(stringify!(#contracts)),*];
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_or_ambiguous_permissions_cannot_generate_requests() {
        for metadata in [
            "reply = Reply, contract = read()",
            "reply = Reply, background = true",
            "reply = Reply, contract = read(), background = true, background = false",
            "reply = Reply, contract = read(), contract = write(), background = false",
        ] {
            let source = format!("{{ #[rpc({metadata})] Request, }} {{ #[worker(passthrough)] Reply, }}");
            assert!(syn::parse_str::<Definitions>(&source).is_err(), "{source}");
        }
    }

    #[test]
    fn unknown_replies_are_rejected_at_the_declaration() {
        let definitions =
            syn::parse_str("{ #[rpc(reply = Missing, contract = read(), background = false)] Request, } {}").unwrap();
        assert!(
            expand(definitions)
                .unwrap_err()
                .to_string()
                .contains("reply is not declared")
        );
    }

    #[test]
    fn only_replay_safe_reads_can_be_opened_to_the_background() {
        let expanded = |contract: &str| {
            let source = format!(
                "{{ #[rpc(reply = Reply, contract = {contract}, background = true)] Request, }} \
                 {{ #[worker(passthrough)] Reply, }}"
            );
            expand(syn::parse_str(&source).unwrap())
        };
        for contract in [
            "bulk_read(a)",
            "live_read(a)",
            "if x { bulk_read(a) } else { live_read(b) }",
            "match x { A => bulk_read(a), B => { live_read(b) } }",
        ] {
            assert!(expanded(contract).is_ok(), "{contract}");
        }
        for contract in [
            "ordered_replayable(a)",
            "bulk_unreplayable(a)",
            "if x { bulk_read(a) } else { ordered_replayable(b) }",
            "if x { bulk_read(a) }",
            "match x { A => bulk_read(a), B => bulk_unreplayable(b) }",
        ] {
            let error = expanded(contract).unwrap_err().to_string();
            assert!(error.contains("background = true requires"), "{contract}: {error}");
        }
    }

    #[test]
    fn reply_less_requests_omit_rpc_request_impl() {
        let source = "{ #[rpc(reply = [], contract = ordered_unreplayable(a), background = false)] Notice, } {}";
        let tokens = expand(syn::parse_str(source).unwrap()).unwrap().to_string();
        assert!(tokens.contains("pub struct Notice"));
        assert!(!tokens.contains("impl crate :: rpc :: RpcRequest for Notice"));
    }

    #[test]
    fn multi_field_bind_and_conditional_background_require_explicit_binding() {
        let missing = "{ #[rpc(reply = [], contract = bulk_read(a), background = !*wait)] Req { wait: bool }, } {}";
        let error = expand(syn::parse_str(missing).unwrap()).unwrap_err().to_string();
        assert!(error.contains("requires bind = [...]"), "{error}");

        let bound = "{ #[rpc(reply = [], contract = bulk_read(a), background = !*wait && timeout.is_none(), bind = [wait, timeout])] Req { id: u8, wait: bool, timeout: Option<u8> }, } {}";
        let tokens = expand(syn::parse_str(bound).unwrap()).unwrap().to_string();
        assert!(tokens.contains("R :: Req { wait , timeout , .. }"));
        assert!(tokens.contains("let allowed : bool = ! * wait && timeout . is_none ()"));
    }
}
