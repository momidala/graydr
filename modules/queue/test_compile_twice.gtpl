template "test_queue_twice" {
  metadata {
    description = "Compile test instantiating the queue module twice, to prove emitted identifiers are per-instance."
    version     = "0.0.1"
  }

  parameters {
    queue {
      provider = {}
      name     = {}
      region   = {}
    }
  }

  resource "first_queue" {
    module = "queue"
    inputs {
      name   = "$queue.name"
      region = "$queue.region"
    }
  }

  # Second instance of the SAME module. Only the name-like input differs, so
  # any collision in the emitted output is a collision of IDENTIFIERS, not of
  # property values.
  resource "second_queue" {
    module = "queue"
    inputs {
      name   = "second-queue"
      region = "$queue.region"
    }
  }

  outputs {
    first_queue_url  = "${first_queue.queue_url}"
    second_queue_url = "${second_queue.queue_url}"
  }
}
