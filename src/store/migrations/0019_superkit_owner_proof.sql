-- Only a newly handed-off original message from the authenticated owner carries this proof.
ALTER TABLE owed_replies ADD COLUMN original_owner_sent_ms INTEGER;

-- When the platform addresses the bot explicitly, preserve the unaddressed control text too.
ALTER TABLE owed_replies ADD COLUMN superkit_text TEXT;
