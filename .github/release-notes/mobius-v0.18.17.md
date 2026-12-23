# mobius 0.18.17

Adds `SessionFileStore::stored_image_reference` and `WorkerPart::StoredImage` in `computer_control` so gateway-ingested desktop screenshots are referenced directly by session file ID without re-reading or copying temporary PNG files through the sandbox.
