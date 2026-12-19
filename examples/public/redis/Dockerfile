FROM redis:8
COPY redis.conf /usr/local/etc/redis/redis.conf
RUN redis-server --version && chown redis:redis /usr/local/etc/redis/redis.conf
CMD ["redis-server", "/usr/local/etc/redis/redis.conf"]
