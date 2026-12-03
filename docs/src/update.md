---
title: Update Zed
description: Update a local Zed installation from a new build.
---

# Update Zed

On Windows, run `script/install-dev-zed.cmd` from the source checkout to install
your local build in `~/.wheelmaker/zed/dev`. By default, it reads the build from
`target/release-fast` and reopens your project directories after installing.
Pass `-BuildDirectory` to use another build directory or `-InstallOnly` to skip
launching the editor.

Use {#action zed::About} in the Command Palette to check the running version.
