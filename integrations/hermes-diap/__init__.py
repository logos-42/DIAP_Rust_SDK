"""DIAP (Decentralized Identity Agent Protocol) gateway platform plugin for Hermes Agent.

Registers the ``diap`` platform with the Hermes Python Plugin SDK. Hermes builds a
:class:`~.adapter.DiapPlatformAdapter` for each gateway connection; the adapter uses
the DIAP gossip envelope over iroh (``diap-sdk`` compatible) to exchange messages
with peer agent node IDs.
"""

from hermes_sdk import Plugin, Services
from hermes_sdk.platform import Platform, PlatformDashboard, PlatformSettings, PlatformTraits

from .adapter import (
    DiapPlatformAdapter,
    create_adapter,
    is_available,
    is_configured,
    seed_from_env,
    standalone_send,
)

plugin = Plugin()


def _available(services: Services, settings: PlatformSettings) -> bool:
    return is_available(services, settings)


def _configured(services: Services, settings: PlatformSettings) -> bool:
    return is_configured(services, settings)


def _seed(services: Services) -> dict[str, object]:
    return seed_from_env(services)


def _create(services: Services, settings: PlatformSettings) -> DiapPlatformAdapter:
    return create_adapter(services, settings)


async def _standalone_send(services: Services, outbound, settings: PlatformSettings):
    return await standalone_send(services, outbound, settings)


plugin.platform(
    Platform(
        name="diap",
        label="DIAP",
        available=_available,
        create=_create,
        standalone_send=_standalone_send,
        configured=_configured,
        seed=_seed,
        home_channel_env="DIAP_HOME_CHANNEL",
        allowed_users_env="DIAP_ALLOWED_USERS",
        allow_all_env="DIAP_ALLOW_ALL_USERS",
        group_allowed_chats_env="DIAP_GROUP_ALLOWED_CHATS",
        dm_policy_env="DIAP_DM_POLICY",
        group_policy_env="DIAP_GROUP_POLICY",
        access_policy=True,
        allowlist_suppresses_pairing=True,
        install_hint=(
            "Install the DIAP transport dependency: "
            "uv pip install 'iroh==0.31.0' into the Hermes runtime, "
            "or reinstall the plugin with dependency consent enabled."
        ),
        dashboard=PlatformDashboard(
            label="DIAP",
            description=(
                "Decentralized agent messaging over DIAP / iroh gossip. "
                "Peers are addressed by their 64-character iroh node ID."
            ),
            docs_url="https://github.com/logos-42/DIAP_Rust_SDK/tree/master/integrations/hermes-diap",
            env_vars=(
                "DIAP_PEERS",
                "DIAP_TRANSPORT",
                "DIAP_TOPIC",
                "DIAP_IDENTITY_FILE",
                "DIAP_HOME_CHANNEL",
            ),
        ),
        traits=PlatformTraits(
            supports_message_editing=False,
            platform_hint=(
                "You are chatting over DIAP, a peer-to-peer agent network. "
                "Replies are sent as plain text to the peer's node ID."
            ),
            emoji="🌐",
        ),
    )
)

__all__ = ["plugin"]
