--
-- PostgreSQL database dump
--

\restrict 2uHJGNv2IqEPi0s1VUPglM1GxFBftdIa4Omdpz6JcL0u0acnBPOGuakL3nKAqc6

-- Dumped from database version 17.12 (Debian 17.12-0+deb13u1)
-- Dumped by pg_dump version 17.12 (Debian 17.12-0+deb13u1)

SET statement_timeout = 0;
SET lock_timeout = 0;
SET idle_in_transaction_session_timeout = 0;
SET transaction_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET xmloption = content;
SET client_min_messages = warning;
SET row_security = off;

--
-- Name: SalesData; Type: SCHEMA; Schema: -; Owner: -
--

CREATE SCHEMA "SalesData";


SET default_tablespace = '';

SET default_table_access_method = heap;

--
-- Name: OrderItems; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public."OrderItems" (
    "OrderId" integer NOT NULL,
    "CustomerId" integer,
    "UnitPrice" numeric(8,2),
    "Net""USD" numeric(8,2),
    quantity integer
);


--
-- Name: OrderReport; Type: VIEW; Schema: SalesData; Owner: -
--

CREATE VIEW "SalesData"."OrderReport" AS
 SELECT "OrderId",
    quantity
   FROM public."OrderItems";


--
-- Name: Customers; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public."Customers" (
    "CustomerId" integer NOT NULL,
    "DisplayName" text NOT NULL
);


--
-- Data for Name: Customers; Type: TABLE DATA; Schema: public; Owner: -
--

INSERT INTO public."Customers" VALUES (7, 'Maple Books');
INSERT INTO public."Customers" VALUES (11, 'Aspen Goods');


--
-- Data for Name: OrderItems; Type: TABLE DATA; Schema: public; Owner: -
--

INSERT INTO public."OrderItems" VALUES (1001, 7, 19.95, 39.90, 2);
INSERT INTO public."OrderItems" VALUES (1002, 11, 12.50, 37.50, 3);


--
-- Name: Customers Customers_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public."Customers"
    ADD CONSTRAINT "Customers_pkey" PRIMARY KEY ("CustomerId");


--
-- Name: OrderItems OrderItems_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public."OrderItems"
    ADD CONSTRAINT "OrderItems_pkey" PRIMARY KEY ("OrderId");


--
-- Name: OrderItems OrderItems_CustomerId_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public."OrderItems"
    ADD CONSTRAINT "OrderItems_CustomerId_fkey" FOREIGN KEY ("CustomerId") REFERENCES public."Customers"("CustomerId");


--
-- PostgreSQL database dump complete
--

\unrestrict 2uHJGNv2IqEPi0s1VUPglM1GxFBftdIa4Omdpz6JcL0u0acnBPOGuakL3nKAqc6

