FROM python:3.13-slim
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
WORKDIR /app
COPY app/ ./app/
RUN python -m compileall -q --invalidation-mode unchecked-hash app \
 && useradd --uid 10001 --no-create-home --shell /usr/sbin/nologin appuser
USER appuser
EXPOSE 8000
CMD ["python", "-m", "app"]
