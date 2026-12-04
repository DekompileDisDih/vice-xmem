# RayQuery replay parity

Export both paths for the same dispatch, ray inputs, guest memory generation
and submission sequence. Use a distinct case for each scene, dispatch, build
generation and test stage. Preserve stable per-dispatch ray IDs. Record the
guest's logical instance, geometry and primitive IDs on both paths.

Feed one JSON object per line to the comparison tool.

```json
{"case":"refit/dispatch7/generation2","ray":0,"mask":255,"hit":{"instance":3,"geometry":1,"primitive":2,"distance":4.5},"candidates":[{"instance":3,"geometry":1,"primitive":2,"accepted":true}]}
{"case":"refit/dispatch7/generation2","ray":1,"mask":255,"hit":null,"candidates":[]}
```

```sh
python3 tools/rt-hit-parity.py guest.jsonl ray-query.jsonl
```

By default the comparison requires exact distances. Use `--distance-abs`
only with a justified tolerance in ray parameter units. Candidate order and
acceptance, masks, IDs, missing rays and hit/miss remain exact. For paths with
unspecified candidate order, record and report the difference before deciding
whether an independent output-level comparison is warranted. Exit codes are
0 for agreement, 1 for mismatches and 2 for invalid input.

Collect cases before and after refit, compact copy, guest-address reuse and
replacement of a BLAS still referenced by an older TLAS. Keep hardware loss
counters and screenshots alongside the traces. A capture exporter and
matched GPU traces are still required. Use publication-time probes and
submission ordering when designing the exporter so host-only addresses and
reused buffers cannot be confused with stable guest IDs.
