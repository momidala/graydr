template "test_queue" {
  metadata {
    description = "Compile test for queue module."
    version     = "0.0.1"
  }

  parameters {
    queue {
      provider = {}
      name     = {}
      region   = {}
    }
  }

  resource "main_queue" {
    module = "queue"
    inputs {
      name   = "$queue.name"
      region = "$queue.region"
    }
  }

  outputs {
    queue_url  = "${main_queue.queue_url}"
    queue_name = "${main_queue.queue_name}"
  }
}
