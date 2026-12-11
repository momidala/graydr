template "test_kubernetes_twice" {
  metadata {
    description = "Compile test instantiating the kubernetes module twice, to prove emitted identifiers are per-instance."
    version     = "0.0.1"
  }

  parameters {
    k8s {
      provider            = {}
      name                = {}
      region              = {}
      vpc_id              = {}
      subnet_ids          = {}
      instance_class      = {}
      resource_group_name = {}
    }
  }

  resource "first_cluster" {
    module = "kubernetes"
    inputs {
      name                = "$k8s.name"
      region              = "$k8s.region"
      vpc_id              = "$k8s.vpc_id"
      subnet_ids          = "$k8s.subnet_ids"
      instance_class      = "$k8s.instance_class"
      resource_group_name = "$k8s.resource_group_name"
    }
  }

  # Second instance of the SAME module. Only the name-like input differs, so
  # any collision in the emitted output is a collision of IDENTIFIERS, not of
  # property values.
  resource "second_cluster" {
    module = "kubernetes"
    inputs {
      name                = "second-cluster"
      region              = "$k8s.region"
      vpc_id              = "$k8s.vpc_id"
      subnet_ids          = "$k8s.subnet_ids"
      instance_class      = "$k8s.instance_class"
      resource_group_name = "$k8s.resource_group_name"
    }
  }

  outputs {
    first_cluster_endpoint  = "${first_cluster.cluster_endpoint}"
    second_cluster_endpoint = "${second_cluster.cluster_endpoint}"
  }
}
