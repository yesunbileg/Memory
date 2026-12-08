import pytest
from test_web_docs_sync import Docs, Notebook

from ai_memory.notebook import NotebookLMError
from ai_memory.store import Store
from ai_memory.web_docs_publication import DocsPublisher, enable_web_docs


@pytest.mark.parametrize("when", ["preflight", "link_confirmation"])
async def test_docs_reject_duplicate_notebook_ids_before_publication_evidence(tmp_path, when):
    class Conflict(Notebook):
        ambiguous = True
        links = 0
        refreshes = 0

        async def list_sources(self):
            rows = await super().list_sources()
            if not self.ambiguous:
                return rows
            if when == "preflight" and not self.links:
                return [
                    {"id": "duplicate", "title": "unrelated"},
                    {"id": "duplicate", "title": "other"},
                ]
            if when == "link_confirmation" and self.links:
                return [*rows, {**rows[0], "drive_document_id": "another-document"}]
            return rows

        async def add_document(self, document_id, title):
            self.links += 1
            return await super().add_document(document_id, title)

        async def refresh_document(self, source_id, receipt, *, refresh=True):
            self.refreshes += 1
            return await super().refresh_document(source_id, receipt, refresh=refresh)

    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "synthetic")
        enable_web_docs(store, 3)
        with store.connection:
            store.connection.execute("""
                INSERT INTO segments(id,state,revision,created_at,content_hash)
                VALUES('SEG-0001','sealed',1,'fixture','content')
            """)
        notebook, docs = Conflict(), Docs()
        publisher = DocsPublisher(store, notebook, docs, lambda *_: None)
        with pytest.raises(NotebookLMError, match="invalid or repeated source IDs"):
            await publisher.publish("SEG-0001", "Owned synthetic material.")
        assert notebook.refreshes == 0
        if when == "preflight":
            assert notebook.links == 0
            assert not docs.documents
        else:
            assert notebook.links == len(docs.writes) == 1
            row = store.connection.execute("SELECT * FROM google_docs_parts").fetchone()
            assert row["source_id"] is None
            assert row["linking"] == 1

        notebook.ambiguous = False
        assert await publisher.publish("SEG-0001", "Owned synthetic material.") == [
            "drive-document-0"
        ]
        assert notebook.links == notebook.refreshes == len(docs.writes) == 1
