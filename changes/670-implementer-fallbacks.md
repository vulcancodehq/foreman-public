# feat(config): declare implementer fallback routes

## What changed

Contract version 2 accepts ordered OpenRouter fallback declarations with explicit harnesses, models, optional effort and minimum credits. Schema validation rejects malformed entries; lint reports each repeated route name once.

## Why

Later route selection and capacity work need one validated configuration shape. Configurations without fallbacks retain their existing parsed shape and launch behavior.
