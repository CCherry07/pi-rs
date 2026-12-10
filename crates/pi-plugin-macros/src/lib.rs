use proc_macro::TokenStream;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::{Ident, ImplItem, ItemImpl, LitStr, Token, parse_macro_input, parse_quote};

#[derive(Default)]
struct ExportArgs {
    factory: bool,
    ratatui: bool,
    id: Option<LitStr>,
}

impl Parse for ExportArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self::default();
        while !input.is_empty() {
            let name: Ident = input.parse()?;
            if name == "factory" {
                if args.factory {
                    return Err(syn::Error::new(name.span(), "duplicate `factory` option"));
                }
                args.factory = true;
            } else if name == "ratatui" {
                if args.ratatui {
                    return Err(syn::Error::new(name.span(), "duplicate `ratatui` option"));
                }
                args.ratatui = true;
            } else if name == "id" {
                input.parse::<Token![=]>()?;
                if args.id.is_some() {
                    return Err(syn::Error::new(name.span(), "duplicate `id` option"));
                }
                args.id = Some(input.parse()?);
            } else {
                return Err(syn::Error::new(
                    name.span(),
                    "expected `factory`, `ratatui`, or `id = \"...\"`",
                ));
            }
            if input.is_empty() {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(args)
    }
}

#[proc_macro_attribute]
pub fn native_plugin(args: TokenStream, item: TokenStream) -> TokenStream {
    export_plugin(args, item, PluginKind::Plugin)
}

/// Prepares a statically linked `Plugin` by deriving hook interests and
/// expanding async callback methods.
#[proc_macro_attribute]
pub fn plugin(args: TokenStream, item: TokenStream) -> TokenStream {
    let args = proc_macro2::TokenStream::from(args);
    if !args.is_empty() {
        return syn::Error::new_spanned(args, "`plugin` does not accept arguments")
            .into_compile_error()
            .into();
    }
    let mut implementation = parse_macro_input!(item as ItemImpl);
    match inject_agent_hook_interests(&mut implementation, quote!(::pi_plugin)) {
        Ok(()) => {
            inject_default_options(&mut implementation);
            ensure_async_trait(
                &mut implementation,
                quote!(::pi_plugin::__plugin_async_trait),
            );
            quote!(#implementation).into()
        }
        Err(error) => error.into_compile_error().into(),
    }
}

/// Expands async callbacks for a statically linked `ProviderPlugin`.
#[proc_macro_attribute]
pub fn provider_plugin(args: TokenStream, item: TokenStream) -> TokenStream {
    expand_static_plugin(
        args,
        item,
        PluginKind::Provider,
        quote!(::pi_plugin::__plugin_async_trait),
    )
}

#[proc_macro_attribute]
pub fn provider(args: TokenStream, item: TokenStream) -> TokenStream {
    export_plugin(args, item, PluginKind::Provider)
}

/// Expands async callbacks for a statically linked `ChannelPlugin`.
#[proc_macro_attribute]
pub fn channel_plugin(args: TokenStream, item: TokenStream) -> TokenStream {
    expand_static_plugin(
        args,
        item,
        PluginKind::Channel,
        quote!(::pi_plugin::__plugin_async_trait),
    )
}

#[proc_macro_attribute]
pub fn channel(args: TokenStream, item: TokenStream) -> TokenStream {
    export_plugin(args, item, PluginKind::Channel)
}

#[derive(Clone, Copy)]
enum PluginKind {
    Plugin,
    Provider,
    Channel,
}

fn expand_static_plugin(
    args: TokenStream,
    item: TokenStream,
    kind: PluginKind,
    async_trait_path: proc_macro2::TokenStream,
) -> TokenStream {
    let args = proc_macro2::TokenStream::from(args);
    if !args.is_empty() {
        return syn::Error::new_spanned(args, "static plugin attributes do not accept arguments")
            .into_compile_error()
            .into();
    }
    let mut implementation = parse_macro_input!(item as ItemImpl);
    let Some((_, trait_path, _)) = &implementation.trait_ else {
        return syn::Error::new_spanned(
            implementation,
            format!(
                "this attribute must annotate an impl of {}",
                kind.trait_name()
            ),
        )
        .into_compile_error()
        .into();
    };
    let actual_trait = trait_path
        .segments
        .last()
        .map(|segment| segment.ident.to_string())
        .unwrap_or_default();
    if actual_trait != kind.trait_name() {
        return syn::Error::new_spanned(
            trait_path,
            format!(
                "this attribute must annotate an impl of {}",
                kind.trait_name()
            ),
        )
        .into_compile_error()
        .into();
    }
    inject_default_options(&mut implementation);
    ensure_async_trait(&mut implementation, async_trait_path);
    quote!(#implementation).into()
}

impl PluginKind {
    fn trait_name(self) -> &'static str {
        match self {
            Self::Plugin => "Plugin",
            Self::Provider => "ProviderPlugin",
            Self::Channel => "ChannelPlugin",
        }
    }
}

fn export_plugin(args: TokenStream, item: TokenStream, kind: PluginKind) -> TokenStream {
    let args = parse_macro_input!(args as ExportArgs);
    let mut implementation = parse_macro_input!(item as ItemImpl);
    match expand_export(args, &mut implementation, kind) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.into_compile_error().into(),
    }
}

fn expand_export(
    args: ExportArgs,
    implementation: &mut ItemImpl,
    kind: PluginKind,
) -> syn::Result<proc_macro2::TokenStream> {
    let Some((_, trait_path, _)) = &implementation.trait_ else {
        return Err(syn::Error::new_spanned(
            implementation,
            "pi plugin export macros must annotate a plugin trait impl",
        ));
    };
    let actual_trait = trait_path
        .segments
        .last()
        .map(|segment| segment.ident.to_string())
        .unwrap_or_default();
    if actual_trait != kind.trait_name() {
        return Err(syn::Error::new_spanned(
            trait_path,
            format!("this macro must annotate an impl of {}", kind.trait_name()),
        ));
    }
    if args.ratatui && !matches!(kind, PluginKind::Plugin) {
        return Err(syn::Error::new_spanned(
            trait_path,
            "the `ratatui` option is only supported on `#[pi_plugin::native_plugin]`",
        ));
    }
    if matches!(kind, PluginKind::Plugin) {
        inject_agent_hook_interests(implementation, quote!(::pi_plugin))?;
    }
    if implementation
        .items
        .iter()
        .any(|item| matches!(item, ImplItem::Fn(function) if function.sig.ident == "id"))
    {
        return Err(syn::Error::new_spanned(
            implementation,
            "native plugin identity is generated by the export macro; remove `id()`",
        ));
    }

    let id = args
        .id
        .map_or_else(|| quote!(env!("CARGO_PKG_NAME")), |id| quote!(#id));
    implementation.items.push(ImplItem::Fn(parse_quote! {
        fn id(&self) -> ::pi_plugin::PluginId {
            ::pi_plugin::PluginId::new(__PI_PLUGIN_ID)
        }
    }));
    if matches!(kind, PluginKind::Channel)
        && !implementation.items.iter().any(
            |item| matches!(item, ImplItem::Fn(function) if function.sig.ident == "channel_id"),
        )
    {
        implementation.items.push(ImplItem::Fn(parse_quote! {
            fn channel_id(&self) -> &str {
                __PI_PLUGIN_ID
            }
        }));
    }

    if args.factory {
        if !implementation
            .items
            .iter()
            .any(|item| matches!(item, ImplItem::Fn(item) if item.sig.ident == "prepare"))
        {
            return Err(syn::Error::new_spanned(
                implementation,
                "the `factory` option requires `prepare` in the plugin trait impl",
            ));
        }
    } else {
        if implementation.items.iter().any(|item| {
            matches!(item, ImplItem::Type(item) if item.ident == "Options")
                || matches!(item, ImplItem::Fn(item) if item.sig.ident == "prepare")
        }) {
            return Err(syn::Error::new_spanned(
                implementation,
                "native plugins defining `Options` or `prepare` must use the `factory` option",
            ));
        }
        implementation.items.push(ImplItem::Fn(parse_quote! {
            fn prepare(
                _context: &::pi_plugin::PrepareContext,
                _options: Self::Options,
            ) -> ::pi_plugin::PrepareResult<Option<Self>> {
                Ok(Some(<Self as ::core::default::Default>::default()))
            }
        }));
    }
    inject_default_options(implementation);
    ensure_async_trait(implementation, quote!(::pi_plugin::__plugin_async_trait));

    let self_type = &implementation.self_ty;
    let (kind_value, trait_type, constructor_name, constructor_alias, channel_abi_version) =
        match kind {
            PluginKind::Plugin => (
                quote!(::pi_plugin::native::NativePluginKind::Plugin as u32),
                quote!(::pi_plugin::Plugin),
                Ident::new("pi_plugin_create_v45", proc_macro2::Span::call_site()),
                quote!(::pi_plugin::native::PluginCreateV45),
                quote!(0),
            ),
            PluginKind::Provider => (
                quote!(::pi_plugin::native::NativePluginKind::Provider as u32),
                quote!(::pi_plugin::ProviderPlugin),
                Ident::new(
                    "pi_provider_plugin_create_v45",
                    proc_macro2::Span::call_site(),
                ),
                quote!(::pi_plugin::native::ProviderPluginCreateV45),
                quote!(0),
            ),
            PluginKind::Channel => (
                quote!(::pi_plugin::native::NativePluginKind::Channel as u32),
                quote!(::pi_plugin::channel::ChannelPlugin),
                Ident::new(
                    "pi_channel_plugin_create_v45",
                    proc_macro2::Span::call_site(),
                ),
                quote!(::pi_plugin::native::ChannelPluginCreateV45),
                quote!(::pi_plugin::native::CHANNEL_PLUGIN_ABI_VERSION),
            ),
        };

    let construct = if args.factory {
        quote! {
            let options = ::pi_plugin::native::decode_plugin_options::<<#self_type as #trait_type>::Options>(options)?;
            <#self_type as #trait_type>::prepare(context, options)
        }
    } else {
        quote! {
            ::pi_plugin::native::ensure_empty_plugin_options(options)?;
            <#self_type as #trait_type>::prepare(context, ())
        }
    };
    let schema = if args.factory {
        quote! {
            ::pi_plugin::native::plugin_options_schema::<<#self_type as #trait_type>::Options>()
        }
    } else {
        quote! {
            ::pi_plugin::native::empty_plugin_options_schema()
        }
    };
    let (ratatui_abi_version, ratatui_fingerprint, ratatui_layout_hash, tui_constructor) = if args
        .ratatui
    {
        (
            quote!(::pi_plugin::native::RATATUI_PLUGIN_ABI_VERSION),
            quote!(::pi_plugin::native::NativeBytes::from_static(
                ::pi_plugin::native::RATATUI_BUILD_FINGERPRINT.as_bytes()
            )),
            quote!(::pi_plugin::native::RATATUI_LAYOUT_HASH),
            quote! {
                #[unsafe(no_mangle)]
                pub fn pi_plugin_create_tui_v45(
                    context: &::pi_plugin::PrepareContext,
                    options: &::pi_plugin::native::PluginOptionsValue,
                ) -> ::core::result::Result<
                    Option<(
                        ::std::sync::Arc<dyn ::pi_plugin::Plugin>,
                        ::std::sync::Arc<dyn ::pi_plugin::ratatui::TuiPlugin>,
                    )>,
                    ::pi_plugin::PrepareError,
                > {
                    let construct = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                        #construct
                    }));
                    match construct {
                        Ok(result) => result.map(|plugin| {
                            plugin.map(|plugin| {
                                let shared = ::std::sync::Arc::new(plugin);
                                let core: ::std::sync::Arc<dyn ::pi_plugin::Plugin> =
                                    shared.clone();
                                let tui: ::std::sync::Arc<dyn ::pi_plugin::ratatui::TuiPlugin> =
                                    shared;
                                (core, tui)
                            })
                        }),
                        Err(_) => Err(::pi_plugin::PrepareError::Initialization(
                            "plugin constructor panicked".to_string(),
                        )),
                    }
                }

                const _: ::pi_plugin::native::PluginCreateTuiV45 = pi_plugin_create_tui_v45;
            },
        )
    } else {
        (
            quote!(0),
            quote!(::pi_plugin::native::NativeBytes::from_static(b"")),
            quote!(0),
            quote! {},
        )
    };

    Ok(quote! {
        const __PI_PLUGIN_ID: &str = #id;

        #implementation

        static __PI_PLUGIN_DESCRIPTOR_V1: ::pi_plugin::native::NativePluginDescriptorV1 =
            ::pi_plugin::native::NativePluginDescriptorV1 {
                abi_version: ::pi_plugin::native::NATIVE_PLUGIN_ABI_VERSION,
                kind: #kind_value,
                id: ::pi_plugin::native::NativeBytes::from_static(__PI_PLUGIN_ID.as_bytes()),
                version: ::pi_plugin::native::NativeBytes::from_static(env!("CARGO_PKG_VERSION").as_bytes()),
                build_fingerprint: ::pi_plugin::native::NativeBytes::from_static(::pi_plugin::native::BUILD_FINGERPRINT.as_bytes()),
                ratatui_abi_version: #ratatui_abi_version,
                ratatui_fingerprint: #ratatui_fingerprint,
                ratatui_layout_hash: #ratatui_layout_hash,
                channel_abi_version: #channel_abi_version,
            };

        #[unsafe(no_mangle)]
        pub extern "C" fn pi_plugin_descriptor_v1() -> *const ::pi_plugin::native::NativePluginDescriptorV1 {
            &__PI_PLUGIN_DESCRIPTOR_V1
        }

        #[unsafe(no_mangle)]
        pub fn #constructor_name(
            context: &::pi_plugin::PrepareContext,
            options: &::pi_plugin::native::PluginOptionsValue,
        ) -> ::core::result::Result<Option<::std::sync::Arc<dyn #trait_type>>, ::pi_plugin::PrepareError> {
            let construct = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                #construct
            }));
            match construct {
                Ok(result) => result.map(|plugin| plugin.map(|plugin| ::std::sync::Arc::new(plugin) as ::std::sync::Arc<dyn #trait_type>)),
                Err(_) => Err(::pi_plugin::PrepareError::Initialization(
                    "plugin constructor panicked".to_string(),
                )),
            }
        }

        const _: #constructor_alias = #constructor_name;

        #tui_constructor

        #[unsafe(no_mangle)]
        pub fn pi_plugin_options_schema_v1() -> ::std::string::String {
            #schema
        }
    })
}

fn inject_default_options(implementation: &mut ItemImpl) {
    if !implementation
        .items
        .iter()
        .any(|item| matches!(item, ImplItem::Type(item) if item.ident == "Options"))
    {
        implementation.items.push(ImplItem::Type(parse_quote! {
            type Options = ();
        }));
    }
}

fn inject_agent_hook_interests(
    implementation: &mut ItemImpl,
    contract_root: proc_macro2::TokenStream,
) -> syn::Result<()> {
    let Some((_, trait_path, _)) = &implementation.trait_ else {
        return Err(syn::Error::new_spanned(
            implementation,
            "`plugin` must annotate an impl of Plugin",
        ));
    };
    if trait_path
        .segments
        .last()
        .is_none_or(|segment| segment.ident != "Plugin")
    {
        return Err(syn::Error::new_spanned(
            trait_path,
            "`plugin` must annotate an impl of Plugin",
        ));
    }
    if implementation.items.iter().any(
        |item| matches!(item, ImplItem::Fn(function) if function.sig.ident == "hook_interests" || function.sig.ident == "session_hook_interests"),
    ) {
        return Err(syn::Error::new_spanned(
            implementation,
            "agent hook interests are generated from implemented callbacks; remove `hook_interests()`",
        ));
    }

    let hook_variants = implementation.items.iter().filter_map(|item| {
        let ImplItem::Fn(function) = item else {
            return None;
        };
        let variant = match function.sig.ident.to_string().as_str() {
            "input" => quote!(Input),
            "before_agent_start" => quote!(BeforeAgentStart),
            "agent_start" => quote!(AgentStart),
            "agent_end" => quote!(AgentEnd),
            "agent_settled" => quote!(AgentSettled),
            "agent_before_settle" => quote!(AgentBeforeSettle),
            "turn_start" => quote!(TurnStart),
            "turn_end" => quote!(TurnEnd),
            "message_start" => quote!(MessageStart),
            "message_update" => quote!(MessageUpdate),
            "message_end" => quote!(MessageEnd),
            "tool_execution_start" => quote!(ToolExecutionStart),
            "tool_execution_update" => quote!(ToolExecutionUpdate),
            "tool_execution_end" => quote!(ToolExecutionEnd),
            "context" => quote!(Context),
            "tool_call" => quote!(ToolCall),
            "tool_result" => quote!(ToolResult),
            _ => return None,
        };
        Some(variant)
    });
    let hook_paths: Vec<_> = hook_variants
        .map(|variant| quote!(#contract_root::AgentHook::#variant))
        .collect();

    let session_paths: Vec<_> = implementation
        .items
        .iter()
        .filter_map(|item| {
            let ImplItem::Fn(function) = item else {
                return None;
            };
            let variant = match function.sig.ident.to_string().as_str() {
                "session_start" => quote!(Start),
                "session_info_changed" => quote!(InfoChanged),
                "model_select" => quote!(ModelSelect),
                "thinking_level_select" => quote!(ThinkingLevelSelect),
                "user_bash" => quote!(UserBash),
                "session_before_switch" => quote!(BeforeSwitch),
                "session_before_fork" => quote!(BeforeFork),
                "session_before_compact" => quote!(BeforeCompact),
                "session_compact" => quote!(Compact),
                "session_compact_failed" => quote!(CompactFailed),
                "session_shutdown" => quote!(Shutdown),
                "session_before_tree" => quote!(BeforeTree),
                "session_tree" => quote!(Tree),
                _ => return None,
            };
            Some(quote!(#contract_root::SessionHook::#variant))
        })
        .collect();
    implementation.items.push(ImplItem::Fn(parse_quote! {
        fn session_hook_interests(&self) -> #contract_root::SessionHookInterests {
            #contract_root::SessionHookInterests::from_hooks(&[#(#session_paths),*])
        }
    }));

    implementation.items.push(ImplItem::Fn(parse_quote! {
        fn hook_interests(&self) -> #contract_root::AgentHookInterests {
            #contract_root::AgentHookInterests::from_hooks(&[
                #(#hook_paths),*
            ])
        }
    }));
    Ok(())
}

fn ensure_async_trait(implementation: &mut ItemImpl, async_trait_path: proc_macro2::TokenStream) {
    let has_async_method = implementation
        .items
        .iter()
        .any(|item| matches!(item, ImplItem::Fn(function) if function.sig.asyncness.is_some()));
    let has_async_trait_attribute = implementation.attrs.iter().any(|attribute| {
        attribute
            .path()
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "async_trait")
    });
    if has_async_method && !has_async_trait_attribute {
        implementation
            .attrs
            .push(parse_quote!(#[#async_trait_path]));
    }
}
