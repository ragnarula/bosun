# A Bosun sandbox template: one Docker container on the provisioner's own
# Docker engine. The container runs the provisioner's `bosun` binary as a
# node, which joins the team with the enrolment token made for this sandbox
# and dials out to the control plane. The session's tools then run in the
# container, in a clone of its repository.
#
# The provisioner needs OpenTofu, and access to the Docker engine. It gives
# every job the variables below; this template uses all of them except
# bosun_version, which a template that downloads `bosun` would use.
#
# Isolation: container. The container shares the host's kernel, and on the
# default bridge network it can reach the host's LAN. Use a Docker network
# with firewall rules, or a VM template, where that matters.

terraform {
  required_providers {
    docker = {
      source  = "kreuzwerker/docker"
      version = "~> 3.0"
    }
  }
}

variable "sandbox_id" {
  type = string
}

variable "node_name" {
  type = string
}

variable "cp_url" {
  type = string
}

variable "join_token" {
  type      = string
  sensitive = true
}

variable "bosun_binary" {
  type = string
}

variable "bosun_version" {
  type    = string
  default = ""
}

# An Ubuntu image with git, curl and ca-certificates. The `bosun` binary is
# copied in, so the image needs nothing of Bosun's.
variable "image" {
  type    = string
  default = "buildpack-deps:noble-scm"
}

# The container's network. A control plane on the provisioner's own machine,
# at a loopback address, needs "host".
variable "network_mode" {
  type    = string
  default = "bridge"
}

resource "docker_image" "base" {
  name         = var.image
  keep_locally = true
}

resource "docker_container" "sandbox" {
  name         = var.node_name
  image        = docker_image.base.image_id
  network_mode = var.network_mode
  # A restarted container starts the node again; it keeps its node token in
  # /work, so it does not need the enrolment token a second time.
  restart = "unless-stopped"
  env = [
    "BOSUN_CP_URL=${var.cp_url}",
    "BOSUN_NODE_NAME=${var.node_name}",
    "BOSUN_JOIN_TOKEN=${var.join_token}",
  ]
  command = [
    "/bin/sh", "-c",
    <<-EOT
      set -e
      mkdir -p /etc/bosun /work
      printf 'cp_url = "%s"\nnode_name = "%s"\nwork_dir = "/work"\n' "$BOSUN_CP_URL" "$BOSUN_NODE_NAME" > /etc/bosun/node.toml
      exec /usr/local/bin/bosun node --config /etc/bosun/node.toml --join "$BOSUN_JOIN_TOKEN"
    EOT
  ]
  upload {
    file       = "/usr/local/bin/bosun"
    source     = var.bosun_binary
    executable = true
  }
  labels {
    label = "bosun.sandbox"
    value = var.sandbox_id
  }
}
