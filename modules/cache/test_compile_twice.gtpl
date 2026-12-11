template "test_cache_twice" {
  metadata {
    description = "Compile test instantiating the cache module twice, to prove emitted identifiers are per-instance."
    version     = "0.0.1"
  }

  parameters {
    cache {
      provider  = {}
      name      = {}
      region    = {}
      node_type = {}
    }
  }

  resource "first_cache" {
    module = "cache"
    inputs {
      name      = "$cache.name"
      region    = "$cache.region"
      node_type = "$cache.node_type"
    }
  }

  # Second instance of the SAME module. Only the name-like input differs, so
  # any collision in the emitted output is a collision of IDENTIFIERS, not of
  # property values.
  resource "second_cache" {
    module = "cache"
    inputs {
      name      = "second-cache"
      region    = "$cache.region"
      node_type = "$cache.node_type"
    }
  }

  outputs {
    first_cache_endpoint  = "${first_cache.endpoint}"
    second_cache_endpoint = "${second_cache.endpoint}"
  }
}
