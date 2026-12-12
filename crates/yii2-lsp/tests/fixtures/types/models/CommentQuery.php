<?php

namespace app\models;

/**
 * Comments, newest first.
 */
class CommentQuery extends \yii\db\ActiveQuery
{
    public function visible()
    {
        return $this->andWhere(['hidden' => 0]);
    }
}
