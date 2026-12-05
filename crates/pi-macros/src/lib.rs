use proc_macro::TokenStream;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::{
    Expr, ExprLit, FnArg, Ident, ItemFn, Lit, LitStr, Meta, PatType, ReturnType, Token, Type,
    parse_macro_input,
};

#[derive(Default)]
struct ToolAttrArgs {
    name: Option<LitStr>,
    label: Option<LitStr>,
    description: Option<LitStr>,
    mode: Option<LitStr>,
}

impl Parse for ToolAttrArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self::default();
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            let value: LitStr = input.parse()?;
            match key.to_string().as_str() {
                "name" => {
                    if args.name.is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `name` option"));
                    }
                    args.name = Some(value);
                }
                "label" => {
                    if args.label.is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `label` option"));
                    }
                    args.label = Some(value);
                }
                "description" => {
                    if args.description.is_some() {
                        return Err(syn::Error::new(
                            key.span(),
                            "duplicate `description` option",
                        ));
                    }
                    args.description = Some(value);
                }
                "mode" => {
                    if args.mode.is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `mode` option"));
                    }
                    args.mode = Some(value);
                }
                _ => {
                    return Err(syn::Error::new(
                        key.span(),
                        "expected `name`, `label`, `description`, or `mode`",
                    ));
                }
            }
            if input.is_empty() {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(args)
    }
}

/// Turns a typed Rust function into a zero-sized [`pi::Tool`] unit struct that can be
/// passed directly to `AgentBuilder::tool(...)`.
///
/// Supported parameter signatures:
/// - `fn tool_name() -> R`
/// - `fn tool_name(args: Args) -> R` (where `Args: DeserializeOwned + JsonSchema`)
/// - `fn tool_name(ctx: ToolContext) -> R`
/// - `fn tool_name(ctx: ToolContext, args: Args) -> R`
///
/// Both `async fn` and synchronous `fn` are supported, and `R` can be any type implementing
/// `pi::IntoToolOutput` (`String`, `&'static str`, `serde_json::Value`, `pi::Json<T>`,
/// `ToolResult`, or `Result<T, E>` where `E: Display`).
#[proc_macro_attribute]
pub fn tool(attr: TokenStream, item: TokenStream) -> TokenStream {
    let attr_args = parse_macro_input!(attr as ToolAttrArgs);
    let function = parse_macro_input!(item as ItemFn);
    match expand_tool(attr_args, function) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.into_compile_error().into(),
    }
}

fn expand_tool(attr: ToolAttrArgs, function: ItemFn) -> syn::Result<proc_macro2::TokenStream> {
    if !function.sig.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &function.sig.generics,
            "`#[pi::tool]` functions cannot declare generic type parameters",
        ));
    }

    let fn_ident = &function.sig.ident;
    let vis = &function.vis;
    let asyncness = &function.sig.asyncness;
    let output = &function.sig.output;
    let block = &function.block;

    let doc_description = extract_doc_comments(&function.attrs);
    let description = match (attr.description, doc_description) {
        (Some(explicit), _) => explicit.value(),
        (None, Some(doc)) => doc,
        (None, None) => {
            return Err(syn::Error::new_spanned(
                &function.sig.ident,
                "`#[pi::tool]` requires `description = \"...\"` or a `///` doc comment",
            ));
        }
    };
    if description.trim().is_empty() {
        return Err(syn::Error::new_spanned(
            &function.sig.ident,
            "tool description must not be empty",
        ));
    }

    let tool_name = attr
        .name
        .map_or_else(|| fn_ident.to_string(), |lit| lit.value());
    let tool_label = attr
        .label
        .map_or_else(|| tool_name.clone(), |lit| lit.value());
    let execution_mode = match attr.mode.as_ref().map(LitStr::value).as_deref() {
        None | Some("parallel") => quote!(::pi::__macro_support::ToolExecutionMode::Parallel),
        Some("sequential") => quote!(::pi::__macro_support::ToolExecutionMode::Sequential),
        Some(other) => {
            return Err(syn::Error::new_spanned(
                attr.mode.unwrap(),
                format!("`mode` must be \"parallel\" or \"sequential\", found {other:?}"),
            ));
        }
    };

    let retained_attrs = function
        .attrs
        .iter()
        .filter(|attr| !attr.path().is_ident("doc"))
        .collect::<Vec<_>>();

    let typed_inputs = function
        .sig
        .inputs
        .iter()
        .map(|arg| match arg {
            FnArg::Typed(pat_type) => Ok(pat_type),
            FnArg::Receiver(receiver) => Err(syn::Error::new_spanned(
                receiver,
                "`#[pi::tool]` cannot be applied to methods taking `self`",
            )),
        })
        .collect::<syn::Result<Vec<&PatType>>>()?;

    let (schema_ty, call_params, execute_invocation) = match typed_inputs.as_slice() {
        [] => (
            quote!(::pi::__macro_support::EmptyToolArgs),
            quote!(),
            if asyncness.is_some() {
                quote! {
                    let _: ::pi::__macro_support::EmptyToolArgs =
                        ::pi::__macro_support::parse_tool_args(__pi_input.get())?;
                    Self::call().await
                }
            } else {
                quote! {
                    let _: ::pi::__macro_support::EmptyToolArgs =
                        ::pi::__macro_support::parse_tool_args(__pi_input.get())?;
                    Self::call()
                }
            },
        ),
        [only] if is_tool_context_type(&only.ty) => {
            let pat = &only.pat;
            let ty = &only.ty;
            (
                quote!(::pi::__macro_support::EmptyToolArgs),
                quote!(#pat: #ty),
                if asyncness.is_some() {
                    quote! {
                        let _: ::pi::__macro_support::EmptyToolArgs =
                            ::pi::__macro_support::parse_tool_args(__pi_input.get())?;
                        Self::call(__pi_context).await
                    }
                } else {
                    quote! {
                        let _: ::pi::__macro_support::EmptyToolArgs =
                            ::pi::__macro_support::parse_tool_args(__pi_input.get())?;
                        Self::call(__pi_context)
                    }
                },
            )
        }
        [only] => {
            let pat = &only.pat;
            let ty = &only.ty;
            (
                quote!(#ty),
                quote!(#pat: #ty),
                if asyncness.is_some() {
                    quote! {
                        let __pi_args: #ty =
                            ::pi::__macro_support::parse_tool_args(__pi_input.get())?;
                        Self::call(__pi_args).await
                    }
                } else {
                    quote! {
                        let __pi_args: #ty =
                            ::pi::__macro_support::parse_tool_args(__pi_input.get())?;
                        Self::call(__pi_args)
                    }
                },
            )
        }
        [ctx_arg, input_arg] => {
            let ctx_pat = &ctx_arg.pat;
            let ctx_ty = &ctx_arg.ty;
            let input_pat = &input_arg.pat;
            let input_ty = &input_arg.ty;
            (
                quote!(#input_ty),
                quote!(#ctx_pat: #ctx_ty, #input_pat: #input_ty),
                if asyncness.is_some() {
                    quote! {
                        let __pi_args: #input_ty =
                            ::pi::__macro_support::parse_tool_args(__pi_input.get())?;
                        Self::call(__pi_context, __pi_args).await
                    }
                } else {
                    quote! {
                        let __pi_args: #input_ty =
                            ::pi::__macro_support::parse_tool_args(__pi_input.get())?;
                        Self::call(__pi_context, __pi_args)
                    }
                },
            )
        }
        _ => {
            return Err(syn::Error::new_spanned(
                &function.sig.inputs,
                "`#[pi::tool]` expects `(args: Args)` or `(context: ToolContext, args: Args)`; group parameters into a `#[derive(Deserialize, JsonSchema)]` struct",
            ));
        }
    };

    let call_output = match output {
        ReturnType::Default => quote!(()),
        ReturnType::Type(_, ty) => quote!(#ty),
    };

    Ok(quote! {
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, Default)]
        #vis struct #fn_ident;

        impl #fn_ident {
            #(#retained_attrs)*
            #vis #asyncness fn call(#call_params) -> #call_output #block
        }

        #[::pi::__macro_support::async_trait]
        impl ::pi::__macro_support::Tool for #fn_ident {
            fn spec(&self) -> ::pi::__macro_support::ToolSpec {
                ::pi::__macro_support::build_tool_spec::<#schema_ty>(
                    #tool_name,
                    #tool_label,
                    #description,
                    #execution_mode,
                )
            }

            async fn execute(
                &self,
                __pi_context: ::pi::__macro_support::ToolContext,
                _call_id: ::pi::__macro_support::ToolCallId,
                __pi_input: ::std::sync::Arc<::pi::__macro_support::RawValue>,
                _updates: ::pi::__macro_support::ToolUpdateSink,
            ) -> ::core::result::Result<
                ::pi::__macro_support::ToolResult,
                ::pi::__macro_support::ToolError,
            > {
                __pi_context
                    .signal()
                    .check()
                    .map_err(|_| ::pi::__macro_support::ToolError::Aborted)?;
                let __pi_out = { #execute_invocation };
                ::pi::__macro_support::IntoToolOutput::into_tool_output(__pi_out)
            }
        }
    })
}

fn extract_doc_comments(attrs: &[syn::Attribute]) -> Option<String> {
    let mut lines = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let Meta::NameValue(meta) = &attr.meta
            && let Expr::Lit(ExprLit {
                lit: Lit::Str(lit), ..
            }) = &meta.value
        {
            lines.push(lit.value().trim().to_string());
        }
    }
    let joined = lines.join("\n").trim().to_string();
    (!joined.is_empty()).then_some(joined)
}

fn is_tool_context_type(ty: &Type) -> bool {
    match ty {
        Type::Path(type_path) => type_path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "ToolContext"),
        Type::Reference(reference) => is_tool_context_type(&reference.elem),
        _ => false,
    }
}
