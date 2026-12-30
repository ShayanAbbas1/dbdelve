BEGIN;
CREATE TABLE customers (
    customer_id integer PRIMARY KEY,
    customer_name text NOT NULL,
    city text NOT NULL,
    joined_on date NOT NULL
);
CREATE TABLE products (
    sku varchar(24) PRIMARY KEY,
    product_name text NOT NULL,
    unit_price numeric(8,2) NOT NULL,
    in_stock integer NOT NULL
);
CREATE TABLE orders (
    order_id integer PRIMARY KEY,
    placed_on date NOT NULL,
    customer text NOT NULL,
    item text NOT NULL,
    quantity integer NOT NULL CHECK (quantity > 0),
    total_usd numeric(8,2) NOT NULL,
    status varchar(24) NOT NULL
);
INSERT INTO customers VALUES
    (101, 'Maya Chen', 'Portland', '2025-03-28'),
    (102, 'Theo Park', 'Boston', '2025-07-17'),
    (103, 'Nina Cole', 'Chicago', '2025-08-09'),
    (104, 'Iris Young', 'Austin', '2025-09-02'),
    (105, 'Luca Diaz', 'Seattle', '2025-10-15');
INSERT INTO products VALUES
    ('MG-01', 'Stoneware mug', 24.00, 39),
    ('JR-03', 'Glass tea jar', 19.50, 52),
    ('KT-02', 'Pour-over kit', 64.00, 17),
    ('FL-08', 'Hiking flask', 35.00, 28),
    ('TB-04', 'Canvas tote', 18.50, 81);
INSERT INTO orders VALUES
    (1001, '2026-02-02', 'Maya Chen', 'Stoneware mug', 2, 48.00, 'Delivered'),
    (1002, '2026-02-03', 'Theo Park', 'Pour-over kit', 1, 64.00, 'Delivered'),
    (1003, '2026-02-04', 'Nina Cole', 'Glass tea jar', 3, 58.50, 'Shipped'),
    (1004, '2026-02-05', 'Iris Young', 'Hiking flask', 1, 35.00, 'Shipped'),
    (1005, '2026-02-06', 'Luca Diaz', 'Canvas tote', 2, 37.00, 'Packed'),
    (1006, '2026-02-07', 'Maya Chen', 'Glass tea jar', 1, 19.50, 'Pending');
CREATE INDEX orders_status_idx ON orders (status);
ALTER TABLE orders COMMENT= 'Snapshot of shop purchases for fulfillment.';
COMMIT;
ANALYZE TABLE orders;
