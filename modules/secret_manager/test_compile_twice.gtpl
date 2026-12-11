template "test_secret_manager_twice" {
  metadata {
    description = "Compile test instantiating the secret_manager module twice, to prove emitted identifiers are per-instance."
    version     = "0.0.1"
  }

  parameters {
    secret_manager {
      provider = {}
      name     = {}
      region   = {}
    }
  }

  resource "first_secret" {
    module = "secret_manager"
    inputs {
      name   = "$secret_manager.name"
      region = "$secret_manager.region"
    }
  }

  # Second instance of the SAME module. Only the name-like input differs, so
  # any collision in the emitted output is a collision of IDENTIFIERS, not of
  # property values.
  resource "second_secret" {
    module = "secret_manager"
    inputs {
      name   = "second-secret"
      region = "$secret_manager.region"
    }
  }

  outputs {
    first_secret_arn  = "${first_secret.secret_arn}"
    second_secret_arn = "${second_secret.secret_arn}"
  }
}
