import pytest


@pytest.fixture
def isolate_mask_helpers(monkeypatch):
    """Opt in only for protocol fixtures that provide their own native child."""
    from ai_memory import privacy

    # Replace ambient package discovery, not the masking functions. The
    # protocol test's explicit fake or pinned real binary is still exercised.
    # Real packaged integration and full redaction tests don't use this.
    for name in (
        "rust_assignment_guard",
        "rust_assignment_mask",
        "rust_cookie_guard",
        "rust_entropy_proof",
        "rust_env_profile",
        "rust_json_profile",
        "rust_mask_pair",
        "rust_mask_shape",
        "rust_mixed_profiles",
        "rust_pem_guard",
        "rust_provider_guard",
        "rust_provider_url",
        "rust_query_rule",
        "rust_residual_proof",
        "rust_yaml_guard",
        "rust_yaml_profile",
    ):
        module = getattr(privacy, name)
        if hasattr(module, "bundled_helper"):
            monkeypatch.setattr(module, "bundled_helper", lambda _name: None)
