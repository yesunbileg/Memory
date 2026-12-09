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


@pytest.fixture
def qualified_local_mask_protocol(monkeypatch):
    """Exercise fake native packets under their pinned CPython 3.12 route.

    Only module-local runtime qualification is simulated; the real Unicode
    oracle, packet validation, local masking, and unsupported-runtime fallback
    remain independent. No production interpreter or outbound path is changed.
    """
    from ai_memory import rust_cookie_guard, rust_provider_url, rust_yaml_guard

    class QualifiedRuntime:
        def __init__(self, original):
            self._original = original
            self.version_info = (3, 12, 0, "final", 0)

        def __getattr__(self, name):
            return getattr(self._original, name)

    for module in (rust_cookie_guard, rust_provider_url, rust_yaml_guard):
        monkeypatch.setattr(module, "sys", QualifiedRuntime(module.sys))
