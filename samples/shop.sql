-- A small web shop with a lot of orders. Run the whole script with F5.
-- It creates about 1.2 million rows.

CREATE DATABASE shop;
USE shop;

CREATE TABLE customers (
    id       INT IDENTITY PRIMARY KEY,
    name     VARCHAR(60) NOT NULL,
    email    VARCHAR(80) NOT NULL UNIQUE,
    country  VARCHAR(20) NOT NULL,
    joined   DATE NOT NULL,
    active   BOOLEAN NOT NULL DEFAULT TRUE
);

CREATE TABLE products (
    id       INT PRIMARY KEY,
    name     VARCHAR(60) NOT NULL,
    category VARCHAR(20) NOT NULL,
    price    DECIMAL(10,2) NOT NULL CHECK (price > 0)
);

CREATE TABLE orders (
    id          INT PRIMARY KEY,
    customer_id INT NOT NULL REFERENCES customers,
    placed      TIMESTAMP NOT NULL,
    status      VARCHAR(12) NOT NULL CHECK (status IN ('open', 'shipped', 'returned')),
    note        TEXT
);

CREATE TABLE order_items (
    order_id   INT NOT NULL REFERENCES orders ON DELETE CASCADE,
    line       SMALLINT NOT NULL,
    product_id INT NOT NULL REFERENCES products,
    quantity   INT NOT NULL CHECK (quantity > 0),
    price      DECIMAL(10,2) NOT NULL,
    PRIMARY KEY (order_id, line)
);

INSERT INTO customers (name, email, country, joined, active)
SELECT CASE n % 10 WHEN 0 THEN 'Ada' WHEN 1 THEN 'Grace' WHEN 2 THEN 'Linus' WHEN 3 THEN 'Edgar' WHEN 4 THEN 'Barbara'
                   WHEN 5 THEN 'Ken' WHEN 6 THEN 'Margaret' WHEN 7 THEN 'Dennis' WHEN 8 THEN 'Radia' ELSE 'Tony' END
       || ' ' ||
       CASE n / 10 % 8 WHEN 0 THEN 'Archer' WHEN 1 THEN 'Baker' WHEN 2 THEN 'Cooper' WHEN 3 THEN 'Dyer'
                       WHEN 4 THEN 'Fisher' WHEN 5 THEN 'Mason' WHEN 6 THEN 'Potter' ELSE 'Weaver' END,
       'user' || n || '@example.com',
       CASE n % 7 WHEN 0 THEN 'Germany' WHEN 1 THEN 'France' WHEN 2 THEN 'Japan' WHEN 3 THEN 'Brazil' WHEN 4 THEN 'Canada' ELSE 'United States' END,
       CAST('2019-01-01' AS DATE) + n * 37 % 2000,
       n % 13 <> 0
  FROM generate_series(1, 50000) AS g(n);

INSERT INTO products
SELECT n,
       CASE n % 6 WHEN 0 THEN 'Lamp' WHEN 1 THEN 'Chair' WHEN 2 THEN 'Notebook' WHEN 3 THEN 'Kettle' WHEN 4 THEN 'Backpack' ELSE 'Headphones' END || ' ' || n,
       CASE n % 6 WHEN 0 THEN 'Home' WHEN 1 THEN 'Furniture' WHEN 2 THEN 'Office' WHEN 3 THEN 'Kitchen' WHEN 4 THEN 'Travel' ELSE 'Audio' END,
       5 + n * 7919 % 20000 / 100.0
  FROM generate_series(1, 1000) AS g(n);

INSERT INTO orders
SELECT n,
       n * 7919 % 50000 + 1,
       CAST(CAST('2022-01-01' AS DATE) + n / 350 AS TIMESTAMP),
       CASE WHEN n % 20 = 0 THEN 'returned' WHEN n > 395000 THEN 'open' ELSE 'shipped' END,
       CASE WHEN n % 50 = 0 THEN 'Leave with the neighbour' END
  FROM generate_series(1, 400000) AS g(n);

INSERT INTO order_items
SELECT o.id, l.n, p.id, o.id % 4 + 1, p.price
  FROM orders o
  JOIN generate_series(1, 3) AS l(n) ON l.n <= o.id % 5
  JOIN products p ON p.id = (o.id * 31 + l.n * 17) % 1000 + 1;

CREATE INDEX ix_orders_customer ON orders (customer_id);
CREATE INDEX ix_items_product ON order_items (product_id);

CREATE VIEW sales AS
SELECT o.id AS order_id, o.placed, o.status, c.id AS customer_id, c.name AS customer, c.country,
       p.name AS product, p.category, i.quantity, i.quantity * i.price AS amount
  FROM orders o
  JOIN customers c ON c.id = o.customer_id
  JOIN order_items i ON i.order_id = o.id
  JOIN products p ON p.id = i.product_id;

-- Revenue by country.
SELECT country,
       COUNT(DISTINCT order_id) AS orders,
       SUM(amount)              AS revenue
  FROM sales
 WHERE status <> 'returned'
 GROUP BY country
 ORDER BY revenue DESC;

-- The three best products of every category.
SELECT category, place, product, revenue
  FROM (SELECT category, product, SUM(amount) AS revenue,
               RANK() OVER (PARTITION BY category ORDER BY SUM(amount) DESC) AS place
          FROM sales
         GROUP BY category, product) AS ranked
 WHERE place <= 3
 ORDER BY category, place;
