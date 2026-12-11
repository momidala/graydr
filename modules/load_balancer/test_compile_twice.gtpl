template "test_load_balancer_twice" {
  metadata {
    description = "Compile test instantiating the load_balancer module twice in one template."
    version     = "0.0.1"
  }

  parameters {
    lb {
      provider   = {}
      name       = {}
      region     = {}
      subnet_ids = {}
    }
  }

  resource "first_lb" {
    module = "load_balancer"
    inputs {
      name       = "$lb.name-first"
      region     = "$lb.region"
      subnet_ids = "$lb.subnet_ids"
    }
  }

  resource "second_lb" {
    module = "load_balancer"
    inputs {
      name       = "$lb.name-second"
      region     = "$lb.region"
      subnet_ids = "$lb.subnet_ids"
    }
  }

  outputs {
    first_lb_dns_name  = "${first_lb.dns_name}"
    second_lb_dns_name = "${second_lb.dns_name}"
  }
}
