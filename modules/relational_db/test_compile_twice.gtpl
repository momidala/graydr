template "test_relational_db_twice" {
  metadata {
    description = "Compile test instantiating the relational_db module twice, to prove emitted identifiers are per-instance."
    version     = "0.0.1"
  }

  parameters {
    db {
      provider       = {}
      name           = {}
      region         = {}
      db_username    = {}
      db_password    = {}
      instance_class = {}
      vpc_id         = {}
      subnet_ids     = {}
    }
  }

  resource "first_db" {
    module = "relational_db"
    inputs {
      name           = "$db.name"
      region         = "$db.region"
      db_username    = "$db.db_username"
      db_password    = "$db.db_password"
      instance_class = "$db.instance_class"
      vpc_id         = "$db.vpc_id"
      subnet_ids     = "$db.subnet_ids"
    }
  }

  # Second instance of the SAME module. Only the name-like input differs, so
  # any collision in the emitted output is a collision of IDENTIFIERS, not of
  # property values.
  resource "second_db" {
    module = "relational_db"
    inputs {
      name           = "second-db"
      region         = "$db.region"
      db_username    = "$db.db_username"
      db_password    = "$db.db_password"
      instance_class = "$db.instance_class"
      vpc_id         = "$db.vpc_id"
      subnet_ids     = "$db.subnet_ids"
    }
  }

  outputs {
    first_db_endpoint  = "${first_db.endpoint}"
    second_db_endpoint = "${second_db.endpoint}"
  }
}
