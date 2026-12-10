// Copyright 2026 The NativeLink Authors. All rights reserved.
//
// Licensed under the Functional Source License, Version 1.1, Apache 2.0 Future License (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    See LICENSE file for details
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use core::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use nativelink_config::stores::MemorySpec;
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_metric::MetricsComponent;
use nativelink_store::memory_store::MemoryStore;
use nativelink_store::metrics_store::MetricsStore;
use nativelink_util::buf_channel::{DropCloserReadHalf, DropCloserWriteHalf};
use nativelink_util::common::DigestInfo;
use nativelink_util::health_utils::{HealthStatusIndicator, default_health_status_indicator};
use nativelink_util::metrics::StoreType;
use nativelink_util::metrics_for_tests;
use nativelink_util::store_trait::{
    RemoveItemCallback, Store, StoreDriver, StoreKey, StoreLike, UploadSizeInfo,
};
use pretty_assertions::assert_eq;

const HASH1: &str = "0123456789abcdef000000000000000000010000000000000123456789abcdef";
const HASH2: &str = "0123456789abcdef000000000000000000020000000000000123456789abcdef";

/// A store whose every call fails with `code`.
#[derive(MetricsComponent)]
struct FailingStore {
    code: Code,
}

default_health_status_indicator!(FailingStore);

#[async_trait]
impl StoreDriver for FailingStore {
    async fn post_init(self: Arc<Self>) -> Result<(), Error> {
        Ok(())
    }

    async fn has_with_results(
        self: Pin<&Self>,
        _keys: &[StoreKey<'_>],
        _results: &mut [Option<u64>],
    ) -> Result<(), Error> {
        Err(make_err!(self.code, "has failed"))
    }

    async fn update(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        _reader: DropCloserReadHalf,
        _upload_size: UploadSizeInfo,
    ) -> Result<u64, Error> {
        Err(make_err!(self.code, "update failed"))
    }

    async fn get_part(
        self: Pin<&Self>,
        _key: StoreKey<'_>,
        _writer: &mut DropCloserWriteHalf,
        _offset: u64,
        _length: Option<u64>,
    ) -> Result<(), Error> {
        Err(make_err!(self.code, "get_part failed"))
    }

    fn inner_store(&self, _key: Option<StoreKey>) -> &'_ dyn StoreDriver {
        self
    }

    fn as_any(&self) -> &(dyn core::any::Any + Sync + Send + 'static) {
        self
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn core::any::Any + Sync + Send + 'static> {
        self
    }

    fn register_remove_callback(
        self: Arc<Self>,
        _callback: Arc<dyn RemoveItemCallback>,
    ) -> Result<(), Error> {
        Ok(())
    }
}

fn metrics_store(name: &str, inner: Arc<dyn StoreDriver>) -> Store {
    Store::new(MetricsStore::new(
        Arc::new(Store::new(inner)),
        name,
        StoreType::Memory,
    ))
}

/// The value of `store_operations` for one store and result.
fn operations(store: &str, result: &str) -> u64 {
    metrics_for_tests::value(
        "store_operations",
        &[("store.name", store), ("cache.operation.result", result)],
    )
}

/// The number of duration samples of one store.
fn duration_samples(store: &str) -> u64 {
    metrics_for_tests::value("store_operation_duration", &[("store.name", store)])
}

#[nativelink_test]
async fn has_error_counts_each_key_as_error() -> Result<(), Error> {
    metrics_for_tests::install();
    let store = metrics_store(
        "has_error",
        Arc::new(FailingStore {
            code: Code::Unavailable,
        }),
    );

    let keys = [
        DigestInfo::try_new(HASH1, 1)?.into(),
        DigestInfo::try_new(HASH2, 1)?.into(),
    ];
    let mut results = [None, None];
    assert!(store.has_with_results(&keys, &mut results).await.is_err());

    assert_eq!(operations("has_error", "error"), 2);
    assert_eq!(operations("has_error", "miss"), 0);
    // One sample for the call, not one for each key.
    assert_eq!(duration_samples("has_error"), 1);
    Ok(())
}

#[nativelink_test]
async fn has_counts_hits_and_misses_with_one_duration_sample() -> Result<(), Error> {
    metrics_for_tests::install();
    let store = metrics_store("has_batch", MemoryStore::new(&MemorySpec::default()));
    let present = DigestInfo::try_new(HASH1, 1)?;
    store.update_oneshot(present, "a".into()).await?;

    let keys = [present.into(), DigestInfo::try_new(HASH2, 1)?.into()];
    let mut results = [None, None];
    store.has_with_results(&keys, &mut results).await?;

    assert_eq!(operations("has_batch", "hit"), 1);
    assert_eq!(operations("has_batch", "miss"), 1);
    // One write and one `has` call.
    assert_eq!(duration_samples("has_batch"), 2);
    Ok(())
}

#[nativelink_test]
async fn get_part_not_found_counts_as_miss() -> Result<(), Error> {
    metrics_for_tests::install();
    let store = metrics_store("get_not_found", MemoryStore::new(&MemorySpec::default()));
    let present = DigestInfo::try_new(HASH1, 1)?;
    store.update_oneshot(present, "a".into()).await?;

    store.get_part_unchunked(present, 0, None).await?;
    let missing = store
        .get_part_unchunked(DigestInfo::try_new(HASH2, 1)?, 0, None)
        .await;
    assert_eq!(missing.unwrap_err().code, Code::NotFound);

    assert_eq!(operations("get_not_found", "success"), 2); // write + read
    assert_eq!(operations("get_not_found", "miss"), 1);
    assert_eq!(operations("get_not_found", "error"), 0);
    Ok(())
}

#[nativelink_test]
async fn get_part_failure_counts_as_error() -> Result<(), Error> {
    metrics_for_tests::install();
    let store = metrics_store(
        "get_error",
        Arc::new(FailingStore {
            code: Code::Internal,
        }),
    );

    let result = store
        .get_part_unchunked(DigestInfo::try_new(HASH1, 1)?, 0, None)
        .await;
    assert!(result.is_err());

    assert_eq!(operations("get_error", "error"), 1);
    assert_eq!(operations("get_error", "miss"), 0);
    Ok(())
}
