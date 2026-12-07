CREATE TABLE t (a TEXT DEFAULT '-- not', b TEXT DEFAULT 'it''s /* not */');
-- real
SELECT "col--x", 'a' FROM t; -- trailing
/* block
   comment */
SELECT $$ -- inside dollar quote $$;
SELECT $tag$ /* inside */ $tag$;
SELECT 1 /* inline */;
SELECT E'it\'s -- not'; -- real after E string
