use std::{
    borrow::Cow,
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Mutex},
};

use anyhow::{Context as _, Result, anyhow};
use futures::{FutureExt as _, channel::oneshot, future::BoxFuture};
use js_sys::{Uint8Array, WebAssembly};
use language::{GrammarLoader, LanguageQueries, QueryFile, QueryFileContents};
use language_core::ParseableLanguage;
use rpc::{AnyProtoClient, proto};
use sha2::{Digest as _, Sha256};
use wasm_bindgen::{JsCast as _, JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::JsFuture;

// Matches `-C link-arg=--max-memory=1073741824` (1 GiB / 64 KiB = 16384 pages) in build.ps1.
const HOST_MEMORY_MAX_PAGES: u32 = 16_384;

thread_local! {
    static LINKED_GRAMMARS: RefCell<HashMap<String, tree_sitter::Language>> =
        RefCell::new(HashMap::new());
}

#[wasm_bindgen(module = "/src/grammar_loader.js")]
unsafe extern "C" {
    #[wasm_bindgen(js_name = fetchGrammarBytes)]
    fn fetch_grammar_bytes_js(url: &str) -> js_sys::Promise;

    #[wasm_bindgen(js_name = decompressGzipBytes)]
    fn decompress_gzip_bytes_js(bytes: &Uint8Array) -> js_sys::Promise;

    #[wasm_bindgen(js_name = readCachedGrammar)]
    fn read_cached_grammar_js(name: &str, expected_sha256: &str) -> js_sys::Promise;

    #[wasm_bindgen(js_name = writeCachedGrammar)]
    fn write_cached_grammar_js(name: &str, sha256: &str, bytes: &Uint8Array) -> js_sys::Promise;
}

pub struct WebGrammarLoader {
    asset_base: String,
    proto_client: Mutex<Option<AnyProtoClient>>,
}

impl WebGrammarLoader {
    pub fn new(asset_base: String) -> Self {
        let asset_base = if asset_base.ends_with('/') {
            asset_base
        } else {
            format!("{asset_base}/")
        };
        Self {
            asset_base,
            proto_client: Mutex::new(None),
        }
    }

    pub fn set_proto_client(&self, proto_client: AnyProtoClient) {
        if let Ok(mut guard) = self.proto_client.lock() {
            *guard = Some(proto_client);
        }
    }

    fn proto_client(&self) -> Result<AnyProtoClient> {
        self.proto_client
            .lock()
            .map_err(|_| anyhow!("grammar loader RPC lock poisoned"))?
            .clone()
            .context("Remote RPC client is not connected yet")
    }

    pub fn builtin_grammar_loader(
        self: &Arc<Self>,
        grammar_name: String,
        wasm_file: &'static str,
    ) -> GrammarLoader {
        let url = format!("{}grammars/{wasm_file}", self.asset_base);
        Arc::new(move || {
            let grammar_name = grammar_name.clone();
            let url = url.clone();
            run_on_browser_thread(async move {
                let bytes = fetch_grammar_bytes(&url).await?;
                link_grammar_bytes(grammar_name, bytes).await
            })
        })
    }

    pub fn extension_grammar_loader(
        self: &Arc<Self>,
        grammar_name: String,
        expected_sha256: String,
    ) -> GrammarLoader {
        let loader = self.clone();
        Arc::new(move || {
            let loader = loader.clone();
            let grammar_name = grammar_name.clone();
            let expected_sha256 = expected_sha256.clone();
            run_on_browser_thread(async move {
                if let Some(cached_bytes) =
                    read_cached_grammar(&grammar_name, &expected_sha256).await
                    && sha256_hex(&cached_bytes) == expected_sha256
                {
                    return link_grammar_bytes(grammar_name, cached_bytes).await;
                }

                let proto_client = loader.proto_client()?;
                let response = proto_client
                    .request(proto::GetExtensionGrammar {
                        grammar_name: grammar_name.clone(),
                    })
                    .await
                    .with_context(|| {
                        format!("fetching extension grammar {grammar_name} over RPC")
                    })?;

                let raw_bytes = decompress_gzip_bytes(&response.gzipped_wasm)
                    .await
                    .with_context(|| format!("decompressing extension grammar {grammar_name}"))?;
                let actual_sha256 = sha256_hex(&raw_bytes);
                anyhow::ensure!(
                    actual_sha256 == expected_sha256 && actual_sha256 == response.sha256,
                    "extension grammar {grammar_name} SHA-256 mismatch (expected {expected_sha256}, got {actual_sha256})"
                );

                write_cached_grammar(&grammar_name, &expected_sha256, &raw_bytes).await;
                link_grammar_bytes(grammar_name, raw_bytes).await
            })
        })
    }

    pub fn fetch_extension_queries(
        self: &Arc<Self>,
        language_name: String,
    ) -> BoxFuture<'static, Result<LanguageQueries>> {
        let loader = self.clone();
        async move {
            let proto_client = loader.proto_client()?;
            let response = proto_client
                .request(proto::GetExtensionLanguageQueries {
                    language_name: language_name.clone(),
                })
                .await
                .with_context(|| format!("fetching extension queries for {language_name}"))?;
            Ok(LanguageQueries::from_files(
                response.queries.into_iter().filter_map(|query| {
                    let query_file = query.name.parse::<QueryFile>().ok()?;
                    Some(QueryFileContents::new(
                        query_file,
                        Cow::Owned(query.contents),
                    ))
                }),
            ))
        }
        .boxed()
    }
}

fn run_on_browser_thread<T: Send + 'static>(
    future: impl std::future::Future<Output = Result<T>> + 'static,
) -> BoxFuture<'static, Result<T>> {
    let (tx, rx) = oneshot::channel();
    wasm_bindgen_futures::spawn_local(async move {
        let _ = tx.send(future.await);
    });
    async move { rx.await.context("browser grammar loader task cancelled")? }.boxed()
}

fn format_js_error(context: &str, error: JsValue) -> anyhow::Error {
    if let Some(text) = error.as_string() {
        anyhow!("{context}: {text}")
    } else {
        anyhow!("{context}: {error:?}")
    }
}

fn host_memory_and_table() -> Result<(WebAssembly::Memory, WebAssembly::Table, Option<u32>)> {
    let memory: WebAssembly::Memory = wasm_bindgen::memory()
        .dyn_into()
        .map_err(|error| format_js_error("resolving host WebAssembly.Memory", error))?;
    let table: WebAssembly::Table = wasm_bindgen::function_table()
        .dyn_into()
        .map_err(|error| format_js_error("resolving host WebAssembly.Table", error))?;
    let max_pages = memory
        .buffer()
        .is_instance_of::<js_sys::SharedArrayBuffer>()
        .then_some(HOST_MEMORY_MAX_PAGES);
    Ok((memory, table, max_pages))
}

async fn link_grammar_bytes(grammar_name: String, raw_bytes: Vec<u8>) -> Result<ParseableLanguage> {
    let (memory, table, max_pages) = host_memory_and_table()?;
    let js_bytes = Uint8Array::new_from_slice(&raw_bytes);
    // SAFETY: `memory` and `table` belong to the current `zed_web_workspace` Wasm instance,
    // and grammar bytes come either from our signed Web release bundle or the user's trusted Hub.
    let language =
        unsafe { tree_sitter::js_loader::load_language(&memory, &table, &js_bytes, max_pages) }
            .await
            .map_err(|error| {
                format_js_error(
                    &format!("linking Tree-sitter grammar {grammar_name}"),
                    error,
                )
            })?;

    LINKED_GRAMMARS.with_borrow_mut(|grammars| {
        grammars.insert(grammar_name.clone(), language);
    });

    let shared_bytes: Arc<[u8]> = Arc::from(raw_bytes);
    Ok(ParseableLanguage::from_resolver(Arc::new(move || {
        if let Some(existing) =
            LINKED_GRAMMARS.with_borrow(|grammars| grammars.get(&grammar_name).cloned())
        {
            return Ok(existing);
        }
        let (memory, table, max_pages) = host_memory_and_table()?;
        let js_bytes = Uint8Array::new_from_slice(&shared_bytes);
        // SAFETY: `memory` and `table` belong to the calling worker/main Wasm instance.
        let linked = unsafe {
            tree_sitter::js_loader::load_language_sync(&memory, &table, &js_bytes, max_pages)
        }
        .map_err(|error| {
            format_js_error(
                &format!("linking Tree-sitter grammar {grammar_name}"),
                error,
            )
        })?;
        LINKED_GRAMMARS.with_borrow_mut(|grammars| {
            grammars.insert(grammar_name.clone(), linked.clone());
        });
        Ok(linked)
    })))
}

async fn fetch_grammar_bytes(url: &str) -> Result<Vec<u8>> {
    let value = JsFuture::from(fetch_grammar_bytes_js(url))
        .await
        .map_err(|error| format_js_error(&format!("fetching grammar from {url}"), error))?;
    let array: Uint8Array = value
        .dyn_into()
        .map_err(|error| format_js_error("decoding fetched grammar bytes", error))?;
    Ok(array.to_vec())
}

async fn decompress_gzip_bytes(gzipped: &[u8]) -> Result<Vec<u8>> {
    let input = Uint8Array::new_from_slice(gzipped);
    let value = JsFuture::from(decompress_gzip_bytes_js(&input))
        .await
        .map_err(|error| format_js_error("decompressing gzipped grammar", error))?;
    let array: Uint8Array = value
        .dyn_into()
        .map_err(|error| format_js_error("decoding decompressed grammar bytes", error))?;
    Ok(array.to_vec())
}

async fn read_cached_grammar(name: &str, expected_sha256: &str) -> Option<Vec<u8>> {
    let value = JsFuture::from(read_cached_grammar_js(name, expected_sha256))
        .await
        .ok()?;
    if value.is_null() || value.is_undefined() {
        return None;
    }
    let array: Uint8Array = value.dyn_into().ok()?;
    Some(array.to_vec())
}

async fn write_cached_grammar(name: &str, sha256: &str, bytes: &[u8]) {
    let input = Uint8Array::new_from_slice(bytes);
    if let Err(error) = JsFuture::from(write_cached_grammar_js(name, sha256, &input)).await {
        log::debug!("Could not persist cached grammar {name}: {error:?}");
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
