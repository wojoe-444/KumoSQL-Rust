### Changed

- **One bounded file reader.** Every command that reads a size-capped UTF-8 input file now shares one reader, so its messages name the file and the limit the same way. Error kinds and size limits are unchanged.
