-- Where a sponsor's card was dragged to: {"x","y","w"} as fractions of the picture. NULL: `position` and `size` count.
ALTER TABLE sponsors ADD COLUMN place TEXT;
