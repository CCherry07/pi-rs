# starline

A native pi-rs plugin plugin.

~~~sh
pi plugin package
pi plugin verify dist
pi plugin install ./dist
~~~

The first package build completes the seeded Cargo.lock. Commit Cargo.lock afterwards and use
pi plugin package --locked --output dist-next for reproducible builds. Outputs must not already exist.

Packaging builds for the running host and validates the binary with its native loader.
Use a pi-rs binary built from the same SDK checkout, Rust toolchain and Rust flags.
An SDK version alone does not establish Rust ABI compatibility. Never bypass a fingerprint mismatch.

The release workflow builds each target on its native runner, then merges its bundles.
The workflow is a disabled .example: replace the SDK path with a pinned Git dependency, set the matching workflow revision, and rename it to .yml before enabling CI.

After inspecting the release assets, publish with:

~~~sh
pi plugin publish github --bundle dist --repo OWNER/REPO --tag v0.1.0
~~~

This requires an authenticated GitHub CLI and an existing tag. Publication creates a draft first;
a failed upload leaves a draft that can be inspected, and existing assets are never overwritten.
Only listed artifacts and release metadata are uploaded.
