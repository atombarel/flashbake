FROM python:3.13-alpine AS build
WORKDIR /src
COPY total.py .
RUN python -m compileall -b --invalidation-mode checked-hash .
FROM python:3.13-alpine
COPY --from=build /src/total.pyc /app/total.pyc
USER 1001
CMD ["python", "/app/total.pyc"]
