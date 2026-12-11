template "test_container_registry_twice" {
  metadata {
    description = "Compile test instantiating the container_registry module twice, to prove emitted identifiers are per-instance."
    version     = "0.0.1"
  }

  parameters {
    reg {
      provider = {}
      name     = {}
      region   = {}
    }
  }

  resource "first_registry" {
    module = "container_registry"
    inputs {
      name   = "$reg.name"
      region = "$reg.region"
    }
  }

  # Second instance of the SAME module. Only the name-like input differs, so
  # any collision in the emitted output is a collision of IDENTIFIERS, not of
  # property values.
  resource "second_registry" {
    module = "container_registry"
    inputs {
      name   = "second-registry"
      region = "$reg.region"
    }
  }

  outputs {
    first_registry_url  = "${first_registry.registry_url}"
    second_registry_url = "${second_registry.registry_url}"
  }
}
