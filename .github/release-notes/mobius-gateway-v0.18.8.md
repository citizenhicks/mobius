# mobius-gateway 0.18.8

New approval requests expire after 120 seconds by default. An expired approval cannot run the pending tools or grant session access. To change the timeout, set `approval_expiry_seconds` under `[execution]`. Remove that setting before rolling back to 0.18.7. Wire 4 and storage 4 are unchanged.
