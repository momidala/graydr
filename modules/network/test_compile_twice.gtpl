template "test_network_twice" {
  metadata {
    description = "Compile test instantiating the network module twice in one template."
    version     = "0.0.1"
  }

  parameters {
    net {
      provider   = {}
      name       = {}
      region     = {}
      cidr_block = {}
    }
  }

  resource "first_network" {
    module = "network"
    inputs {
      name       = "$net.name-first"
      region     = "$net.region"
      cidr_block = "10.10.0.0/16"
    }
  }

  resource "second_network" {
    module = "network"
    inputs {
      name       = "$net.name-second"
      region     = "$net.region"
      cidr_block = "10.20.0.0/16"
    }
  }

  outputs {
    first_vpc_id  = "${first_network.vpc_id}"
    second_vpc_id = "${second_network.vpc_id}"
  }
}
