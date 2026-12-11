template "test_dns_twice" {
  metadata {
    description = "Compile test instantiating the dns module twice, to prove emitted identifiers are per-instance."
    version     = "0.0.1"
  }

  parameters {
    dns {
      provider = {}
      name     = {}
    }
  }

  resource "first_dns" {
    module = "dns"
    inputs {
      name = "$dns.name"
    }
  }

  # Second instance of the SAME module. Only the name-like input differs, so
  # any collision in the emitted output is a collision of IDENTIFIERS, not of
  # property values.
  resource "second_dns" {
    module = "dns"
    inputs {
      name = "second.example.com"
    }
  }

  outputs {
    first_dns_zone_id  = "${first_dns.zone_id}"
    second_dns_zone_id = "${second_dns.zone_id}"
  }
}
