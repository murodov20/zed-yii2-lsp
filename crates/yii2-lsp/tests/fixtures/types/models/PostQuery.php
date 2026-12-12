<?php

namespace app\models;

use yii\db\ActiveQuery;

class PostQuery extends ActiveQuery
{
    public function published(): self
    {
        return $this->andWhere(['status' => 1]);
    }

    /**
     * @return $this
     */
    public function recent()
    {
        return $this->orderBy(['id' => SORT_DESC]);
    }

    public function countAll(): int
    {
        return (int) $this->count();
    }
}
