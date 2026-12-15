# Reading statistics: why libreboox has none

Research on 2026-12-14 (firmware 4.3.1, `com.onyx.kreader` and the library app, from the vendor code). Owner decision the same day: reading statistics are out of scope.

## Finding

- Every statistics call in the reader and the library is gated on `ClusterManager.isEnabledStatisticsCluster(clusterInfo)`, which returns `ClusterInfo.isChineseCluster()`, that is `region == "CN"`:
  - the reader's upload (`PushStatisticsRequest.checkPushable`, `POST statistics/`),
  - the "clear book" call (`ClearCloudStatisticsRequest`),
  - all the library's cloud reads (`BaseStatisticsAction.isLoadCloudData`).
- The "use cloud index" flag only picks the address once that check has passed.
- libreboox's cluster entry says `"region": "self-hosted"`, so none of these calls is made. The reader keeps its statistics in its local database (`OnyxStatisticsModel`) and the statistics screens read that. The screen's auto-sync switch is hidden outside `CN`.
- The international BOOX cloud is not `CN` either, so this is very probably how the tablet behaves with BOOX's own cloud outside China (not confirmed on the tablet).
- `statistics/usageRecord/save` belongs to speech recognition: quota accounting with the MAC address and the device model.

## Why libreboox does not report `CN`

The region switches much more than statistics: OCR moves to Volcengine (ByteDance), word lookups to Baidu Baike, the index servers to Chinese hosts, and handwriting resources, translation and web fonts change too. That is third-party traffic the project rules out.

## What stays

The 404 telemetry rows in `src/boox/mod.rs` stay as they are; libreboox stores nothing from these routes beyond the method and the route type.
