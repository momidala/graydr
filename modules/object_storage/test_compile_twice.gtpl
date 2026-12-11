template "test_object_storage_twice" {
  metadata {
    description = "Compile test instantiating the object_storage module twice in one template."
    version     = "0.0.1"
  }
  parameters {
    storage {
      provider    = {}
      bucket_name = {}
      region      = {}
    }
  }
  resource "first_storage" {
    module = "object_storage"
    inputs {
      bucket_name = "$storage.bucket_name-first"
      region      = "$storage.region"
    }
  }
  resource "second_storage" {
    module = "object_storage"
    inputs {
      bucket_name = "$storage.bucket_name-second"
      region      = "$storage.region"
    }
  }
  outputs {
    first_bucket_url  = "${first_storage.bucket_url}"
    second_bucket_url = "${second_storage.bucket_url}"
  }
}
