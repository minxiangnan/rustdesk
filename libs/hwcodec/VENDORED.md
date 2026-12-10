# Vendored hwcodec

A copy of https://github.com/rustdesk-org/hwcodec at `ec38eba` (its `externals`
submodule at `8903740`), flattened into this directory, so that a VideoToolbox
fix ships with every build of this fork:

* the rate limit in `cpp/common/util.cpp`;

To take a later upstream commit, copy it over this directory the same way and
re-apply those changes.
