//! Verifies core ABI types remain layout-invariant regardless of `feature = "ratatui"`.

use std::mem::{align_of, size_of};

use pi_plugin::{
    CommandContext, FrozenRegistries, PrepareContext, RegisterContext, RegistriesBuilder, UiContext,
};

#[test]
fn core_abi_types_have_stable_nonzero_layouts() {
    assert!(size_of::<PrepareContext>() > 0);
    assert!(size_of::<CommandContext>() > 0);
    assert!(size_of::<RegisterContext<'_>>() > 0);
    assert!(size_of::<RegistriesBuilder>() > 0);
    assert!(size_of::<FrozenRegistries>() > 0);
    assert!(size_of::<UiContext>() > 0);
    assert!(align_of::<FrozenRegistries>() >= align_of::<usize>());
    #[cfg(feature = "native")]
    {
        use pi_plugin::native::NativePluginDescriptorV1;
        assert!(size_of::<NativePluginDescriptorV1>() > 0);
        println!(
            "ABI_LAYOUT:NativePluginDescriptorV1={}:{}",
            size_of::<NativePluginDescriptorV1>(),
            align_of::<NativePluginDescriptorV1>(),
        );
    }
    // Emit deterministic layout fingerprint when invoked with `--nocapture` so cross-feature
    // CI/shell checks can assert byte-for-byte equality with and without `--features ratatui`.
    println!(
        "ABI_LAYOUT:PrepareContext={}:{};CommandContext={}:{};RegisterContext={}:{};RegistriesBuilder={}:{};FrozenRegistries={}:{};UiContext={}:{}",
        size_of::<PrepareContext>(),
        align_of::<PrepareContext>(),
        size_of::<CommandContext>(),
        align_of::<CommandContext>(),
        size_of::<RegisterContext<'_>>(),
        align_of::<RegisterContext<'_>>(),
        size_of::<RegistriesBuilder>(),
        align_of::<RegistriesBuilder>(),
        size_of::<FrozenRegistries>(),
        align_of::<FrozenRegistries>(),
        size_of::<UiContext>(),
        align_of::<UiContext>(),
    );
}
