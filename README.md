# couchbase-lite-rust [![Build Status](https://github.com/Dushistov/couchbase-lite-rust/actions/workflows/main.yml/badge.svg?branch=master)](https://github.com/Dushistov/couchbase-lite-rust/actions?query=workflow%3ACI+branch%3Amaster)

Rust wrapper for couchbase-lite-core lightweight, embedded, syncable NoSQL database engine.

Quote from [couchbase-lite-core](https://github.com/couchbase/couchbase-lite-core)

> **Couchbase Lite Core** (aka **LiteCore**) is the next-generation core storage and query engine for [Couchbase Lite][CBL]. It provides a cross-platform implementation of the database CRUD and query features, document versioning, and replication/sync.
> All platform implementations of Couchbase Lite (from 2.0 onward) are built atop this core, adding higher-level language & platform bindings. But LiteCore may find other uses too, perhaps for applications that want a fast minimalist data store with map/reduce indexing and queries, but don't need the higher-level features of Couchbase Lite.

## Supported versions

For now supported couchbase-lite-core 3.2, see [Couchbase Software Lifecycle Schedules](https://www.couchbase.com/support-policy/EOL/).

## Optional features

### couchbase-lite-core-sys

With the `git-download` feature enabled, the build script downloads or updates
couchbase-lite-core (C/C++) to the pinned revision in `COUCHBASE_LITE_CORE_SRC_DIR`,
or in `couchbase-lite-core` beside this crate if the variable is unset.
With `git-download` disabled, `COUCHBASE_LITE_CORE_SRC_DIR` is required and must
point to an existing source checkout; the build script does not run Git on it.
After that build script can run CMake 3.19 or newer and the proper build command for you ("build" feature)
or you can build couchbase-lite-core by yourself and provide path to build directory via `COUCHBASE_LITE_CORE_BUILD_DIR` environment variable.
Also it is possible that static libraries in `COUCHBASE_LITE_CORE_BUILD_DIR` has unique placement,
for example if you use cmake to generate XCode/Visual Studio project,
then you can use `COUCHBASE_LITE_CORE_BUILD_DIRS` environment variable in such way: "directory/with/library1^directory/with/library2".
