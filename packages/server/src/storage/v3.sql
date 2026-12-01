-- NULL identifies tasks created before the service recorded the directory's origin.
ALTER TABLE owners ADD COLUMN managed_cwd INTEGER CHECK (managed_cwd IN (0,1));
PRAGMA user_version = 3;
