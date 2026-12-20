FROM php:8.4-cli-alpine AS test
WORKDIR /app
COPY total.php .
RUN php -l total.php
FROM php:8.4-cli-alpine
COPY --from=test --chown=www-data:www-data /app /app
USER www-data
CMD ["php", "/app/total.php"]
