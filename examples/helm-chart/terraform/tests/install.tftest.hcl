mock_provider "helm" {}
mock_provider "kubernetes" {}

variables {
  kubeconfig = "unused"
  registry   = "registry.example.com/v-acme"
  chart      = "acme"
  namespace  = "globex"
  setup_code = "unused"
}

run "default_install" {
  command = plan
  assert {
    condition     = !contains(helm_release.acme.set[*].name, "acme-operator.identityProof.enabled")
    error_message = "Leave identity proof unset unless the setup command requests it."
  }
}

run "cloud_identity" {
  command = plan
  variables {
    identity_proof = true
  }
  assert {
    condition = anytrue([
      for setting in coalesce(helm_release.acme.set, []) :
      setting.name == "acme-operator.identityProof.enabled" && setting.value == "true"
    ])
    error_message = "Enable identity proof for a cloud setup link."
  }
}
