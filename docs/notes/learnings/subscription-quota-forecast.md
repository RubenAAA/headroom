# Learning: subscription quota forecasts need scenarios

- **Evidence window:** `~/headroom-proxy.log`, 2026-12-02 12:09Z to
  2026-12-08 10:16Z. One weekly reset cycle, 109 7d meter samples and 20
  usable 5h reset spans.
- **Source:** live `unified_utilization_sample` events plus the quota statusline
  calculation in `contrib/statusline-cache-perf.sh`.

The old projection `utilization / elapsed_window_fraction` is a constant
calendar-pace scenario. For 7d it spreads consumption evenly over the whole
week, so it can miss both sleep and a busy final work period. It should not be
presented as the single forecast.

The 5h and 7d percentages share Anthropic's meter but have different bucket
sizes. In this evidence window, paired utilization changes across 5h reset
spans gave a median conversion of 0.127 weekly percentage points per 5h
percentage point (span 0.111–0.200). Leave-one-span-out prediction of the
weekly change had 0.34 percentage-point mean absolute error and 0.61 points at
the 90th percentile. This supports converting current 5h use into a weekly
scenario; comparing the two percentages directly is invalid.

For the final 4h 43m before the weekly reset, the three comparable weekday
intervals in this log consumed 0.96%, 5.72%, and 8.35% of the 7d quota. The
statusline now shows one point: the median of the historical interval deltas,
with the converted current 5h rate included as one additional estimate when
calibrated. Require at least three historical intervals before showing a 7d
forecast, and five 5h reset spans before including the converted current-rate
estimate. A walk-forward check had only three earlier intervals with one or
two comparison days; errors were 7.62, 0.36, and 0.98 points. None met the
three-history-sample display threshold, and the current weekly reset had not
yet completed, so the history-based 7d forecast is not validated yet.

`unified_utilization_sample` is emitted when utilization changes, usually in
1% steps. A reset-only change must also be logged: otherwise equal utilization
on either side of a reset can join separate quota windows. The proxy log is
the source history; the statusline keeps a private incremental cache of those
sparse samples and the log offset so it does not rescan the full log on every
refresh. These samples only observe usage seen by Headroom, and one reset
cycle is not enough to validate forecast accuracy.
