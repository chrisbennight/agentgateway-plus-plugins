ALTER TABLE audit_log
    ADD COLUMN image_rate_nanos bigint,
    ADD COLUMN image_count bigint,
    ADD CONSTRAINT positive_image_count CHECK (image_count > 0) NOT VALID,
    ADD CONSTRAINT nonnegative_image_rate CHECK (image_rate_nanos >= 0) NOT VALID;

ALTER TABLE unpriced_models
    DROP CONSTRAINT unpriced_models_price_kind_check,
    ADD CONSTRAINT unpriced_models_price_kind_check CHECK (price_kind IN ('tokens','per_request','images'));
